//! Direct access to time-ordered owners. A wide timestamp or ID affects only its own group.

use super::{LoadBudget, PendingOwner, ROWS_PER_GROUP};
use crate::data::transactions::{SpanKind, Status, Transaction, TransactionRef};
use anyhow::Result;
use rayon::prelude::*;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub id: TransactionRef,
    pub begin: u64,
    pub end: u64,
    pub status: Status,
}

impl From<&Transaction> for Header {
    fn from(tx: &Transaction) -> Self {
        Self {
            id: tx.id,
            begin: tx.begin,
            end: tx.end,
            status: tx.status,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Key {
    begin: u64,
    id: u64,
    description: u32,
}

#[derive(Clone, Copy, Debug)]
struct Relative {
    begin: u32,
    id: u16,
    description: u16,
}

#[derive(Debug)]
enum Group {
    Relative { begin: u64, id: u64, offset: usize },
    Wide { offset: usize },
}

#[derive(Debug, Default)]
enum IdOrder {
    #[default]
    Sorted,
    Nearby(Vec<i8>),
    Permutation(Vec<u32>),
}

impl IdOrder {
    fn build(owners: &[PendingOwner]) -> Result<Self> {
        if owners.windows(2).all(|pair| pair[0].id.0 < pair[1].id.0) {
            return Ok(Self::Sorted);
        }
        let mut order: Vec<u32> = (0..u32::try_from(owners.len())?).collect();
        order.par_sort_unstable_by_key(|&i| owners[i as usize].id.0);
        anyhow::ensure!(
            order
                .windows(2)
                .all(|w| owners[w[0] as usize].id != owners[w[1] as usize].id),
            "duplicate transaction identity"
        );
        let delta = |i: usize, row: u32| i64::from(row) - i as i64;
        if order
            .iter()
            .enumerate()
            .all(|(i, &r)| i8::try_from(delta(i, r)).is_ok())
        {
            Ok(Self::Nearby(
                order
                    .into_iter()
                    .enumerate()
                    .map(|(i, r)| delta(i, r) as i8)
                    .collect(),
            ))
        } else {
            Ok(Self::Permutation(order))
        }
    }

    fn row(&self, i: usize) -> usize {
        match self {
            Self::Sorted => i,
            Self::Nearby(offsets) => i.wrapping_add_signed(isize::from(offsets[i])),
            Self::Permutation(order) => order[i] as usize,
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Sorted => 0,
            Self::Nearby(offsets) => offsets.capacity(),
            Self::Permutation(order) => order.capacity() * size_of::<u32>(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Description {
    pub duration: u64,
    pub status: Status,
    pub kind: SpanKind,
    pub label: u32,
    pub stages: Range<u32>,
}

#[derive(Debug, Default)]
pub(super) struct Owners {
    groups: Vec<Group>,
    relative: Vec<Relative>,
    wide: Vec<Key>,
    descriptions: Vec<(Description, u32)>,
    by_id: IdOrder,
    max_end: Vec<u64>,
}

impl Owners {
    pub fn len(&self) -> usize {
        self.relative.len() + self.wide.len()
    }

    pub fn bytes(&self) -> usize {
        self.relative.capacity() * size_of::<Relative>()
            + self.wide.capacity() * size_of::<Key>()
            + self.groups.capacity() * size_of::<Group>()
            + self.descriptions.capacity() * size_of::<(Description, u32)>()
            + self.by_id.bytes()
            + self.max_end.capacity() * size_of::<u64>()
    }

    pub fn build(
        &mut self,
        owners: &[PendingOwner],
        codes: &[u32],
        budget: &mut LoadBudget,
    ) -> Result<()> {
        budget.charge((owners.len() * size_of::<u32>()) as u64)?;
        self.by_id = IdOrder::build(owners)?;
        let groups = owners.len().div_ceil(ROWS_PER_GROUP);
        budget.charge(
            (groups * (size_of::<Group>() + 4 * size_of::<u64>() + 2 * size_of::<(u64, u64)>()))
                as u64,
        )?;
        self.groups.try_reserve_exact(groups)?;
        let leaves = groups.next_power_of_two();
        self.max_end.resize(leaves * 2, 0);
        let mut small = 0;
        for (i, (group, indices)) in owners
            .chunks(ROWS_PER_GROUP)
            .zip(codes.chunks(ROWS_PER_GROUP))
            .enumerate()
        {
            let begin = group[0].begin;
            let id = group.iter().map(|r| r.id.0).min().unwrap();
            let narrow = u32::try_from(group.last().unwrap().begin - begin).is_ok()
                && group.iter().all(|r| u16::try_from(r.id.0 - id).is_ok())
                && indices.iter().all(|&index| u16::try_from(index).is_ok());
            self.groups.push(if narrow {
                let offset = small;
                small += group.len();
                Group::Relative { begin, id, offset }
            } else {
                Group::Wide {
                    offset: i * ROWS_PER_GROUP - small,
                }
            });
            self.max_end[leaves + i] = group.iter().map(|r| r.end).max().unwrap();
        }
        budget.charge(
            (small * size_of::<Relative>() + (owners.len() - small) * size_of::<Key>()) as u64,
        )?;
        self.relative.try_reserve_exact(small)?;
        self.wide.try_reserve_exact(owners.len() - small)?;
        for (i, (r, &description)) in owners.iter().zip(codes).enumerate() {
            match self.groups[i / ROWS_PER_GROUP] {
                Group::Relative { begin, id, .. } => self.relative.push(Relative {
                    begin: (r.begin - begin) as u32,
                    id: (r.id.0 - id) as u16,
                    description: description as u16,
                }),
                Group::Wide { .. } => self.wide.push(Key {
                    begin: r.begin,
                    id: r.id.0,
                    description,
                }),
            }
        }
        for i in (1..leaves).rev() {
            self.max_end[i] = self.max_end[2 * i].max(self.max_end[2 * i + 1]);
        }
        self.descriptions.shrink_to_fit();
        Ok(())
    }

    pub fn intern(
        &mut self,
        owner: &PendingOwner,
        cache: &mut [u32],
        budget: &mut LoadBudget,
    ) -> Result<u32> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let description = Description {
            duration: owner
                .end
                .checked_sub(owner.begin)
                .ok_or_else(|| anyhow::anyhow!("reversed transaction interval"))?,
            status: owner.status,
            kind: owner.kind,
            label: owner.label,
            stages: owner.stages.clone(),
        };
        let mut h = DefaultHasher::new();
        (
            description.duration,
            description.label,
            &description.stages,
            description.status as u8,
            description.kind as u8,
        )
            .hash(&mut h);
        let slot = super::cache_slot(cache, h.finish(), |&i| {
            self.descriptions
                .get(i as usize)
                .is_none_or(|(d, _)| d == &description)
        });
        if let Some((_, count)) = self
            .descriptions
            .get_mut(*slot as usize)
            .filter(|(d, _)| d == &description)
        {
            *count += 1;
        } else {
            *slot = self.descriptions.len() as u32;
            super::reserve(&mut self.descriptions, 1, |bytes| budget.charge(bytes))?;
            self.descriptions.push((description, 1));
        }
        Ok(*slot)
    }

    pub fn sequences(&self) -> impl Iterator<Item = (u64, Range<u32>)> {
        self.descriptions
            .iter()
            .map(|(d, count)| (u64::from(*count), d.stages.clone()))
    }
    fn key(&self, i: usize) -> Key {
        let local = i % ROWS_PER_GROUP;
        match self.groups[i / ROWS_PER_GROUP] {
            Group::Relative { begin, id, offset } => {
                let r = self.relative[offset + local];
                Key {
                    begin: begin + u64::from(r.begin),
                    id: id + u64::from(r.id),
                    description: u32::from(r.description),
                }
            }
            Group::Wide { offset } => self.wide[offset + local],
        }
    }

    pub fn description(&self, i: usize) -> &Description {
        &self.descriptions[self.key(i).description as usize].0
    }
    pub fn header(&self, i: usize) -> Header {
        let key = self.key(i);
        let d = &self.descriptions[key.description as usize].0;
        Header {
            id: TransactionRef(key.id),
            begin: key.begin,
            end: key.begin + d.duration,
            status: d.status,
        }
    }
    pub fn ordinal(&self, id: TransactionRef) -> Option<usize> {
        let mut lo = 0;
        let mut hi = self.len();
        while lo < hi {
            let mid = usize::midpoint(lo, hi);
            let row = self.by_id.row(mid);
            match self.key(row).id.cmp(&id.0) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(row),
            }
        }
        None
    }

    pub fn visit(
        &self,
        start: u64,
        end: u64,
        mut visit: impl FnMut(usize, Header) -> bool,
    ) -> bool {
        if self.len() == 0 {
            return true;
        }
        let mut node = 1;
        let leaves = self.max_end.len() / 2;
        while node > 0 {
            if self.max_end[node] >= start {
                if node < leaves {
                    node *= 2;
                    continue;
                }
                let first = (node - leaves) * ROWS_PER_GROUP;
                for i in first..(first + ROWS_PER_GROUP).min(self.len()) {
                    let h = self.header(i);
                    if h.begin > end {
                        return true;
                    }
                    if h.end >= start && !visit(i, h) {
                        return false;
                    }
                }
            }
            while node % 2 == 1 {
                node /= 2;
            }
            if node == 0 {
                break;
            }
            node += 1;
        }
        true
    }
}
