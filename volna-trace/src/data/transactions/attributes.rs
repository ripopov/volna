//! Immutable transaction attributes with dictionary storage for table scans.

use super::{AttributeValue, Transaction, TransactionAttribute};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

#[derive(Clone)]
pub struct TransactionAttributes(pub(in crate::data) Storage);

#[derive(Clone)]
pub(in crate::data) enum Storage {
    Owned(Arc<Vec<TransactionAttribute>>),
    Indexed {
        page: Arc<Page>,
        start: u16,
        len: u16,
    },
}

pub(in crate::data) struct Page {
    pub fields: Box<[TransactionAttribute]>,
    pub indices: Box<[u16]>,
}

impl std::fmt::Debug for TransactionAttributes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl From<Vec<TransactionAttribute>> for TransactionAttributes {
    fn from(fields: Vec<TransactionAttribute>) -> Self {
        Self(Storage::Owned(Arc::new(fields)))
    }
}

impl Default for TransactionAttributes {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl TransactionAttributes {
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.0 {
            Storage::Owned(fields) => fields.len(),
            Storage::Indexed { len, .. } => usize::from(*len),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&TransactionAttribute> {
        match &self.0 {
            Storage::Owned(fields) => fields.get(index),
            Storage::Indexed { page, start, len } => (index < usize::from(*len))
                .then(|| &page.fields[usize::from(page.indices[usize::from(*start) + index])]),
        }
    }

    pub fn iter(
        &self,
    ) -> impl ExactSizeIterator<Item = &TransactionAttribute> + Clone + DoubleEndedIterator {
        (0..self.len()).map(|i| &self[i])
    }

    pub(super) fn make_mut(&mut self) -> &mut Vec<TransactionAttribute> {
        if let Storage::Indexed { .. } = self.0 {
            *self = self.iter().cloned().collect::<Vec<_>>().into();
        }
        let Storage::Owned(fields) = &mut self.0 else {
            unreachable!()
        };
        Arc::make_mut(fields)
    }
}

impl std::ops::Index<usize> for TransactionAttributes {
    type Output = TransactionAttribute;
    fn index(&self, i: usize) -> &Self::Output {
        self.get(i).expect("attribute index out of bounds")
    }
}

impl PartialEq for TransactionAttributes {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Serialize for TransactionAttributes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for TransactionAttributes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::deserialize(d).map(Into::into)
    }
}

#[derive(Default)]
pub(in crate::data) struct AttributeEncoder {
    fields: Vec<TransactionAttribute>,
    indices: Vec<u16>,
    lengths: Vec<u16>,
    lookup: HashMap<u64, u16>,
}

impl AttributeEncoder {
    // A row always belongs to one page, even after sorting. Wider rows keep
    // their ordinary representation so the index width never limits a trace.
    pub fn encode(
        &mut self,
        rows: &mut [Transaction],
        row: &mut Transaction,
    ) -> Option<&[TransactionAttribute]> {
        let count = row.attributes.len();
        if self.indices.len() + count > usize::from(u16::MAX) {
            self.flush(rows);
        }
        let len = u16::try_from(count).ok()?;
        let start = self.fields.len();
        self.lengths.push(len);
        for field in std::mem::take(row.attributes_mut()) {
            let hash = fingerprint(&field);
            if let Some(id) = hash.and_then(|key| self.lookup.get(&key)).copied() {
                let prior = &self.fields[usize::from(id)];
                if prior.key == field.key && same_value(&prior.value, &field.value) {
                    self.indices.push(id);
                    continue;
                }
            }
            let id = self.fields.len() as u16;
            if let Some(key) = hash {
                self.lookup.insert(key, id);
            }
            self.fields.push(field);
            self.indices.push(id);
        }
        Some(&self.fields[start..])
    }

    pub fn flush(&mut self, rows: &mut [Transaction]) {
        if self.lengths.is_empty() {
            return;
        }
        let page = Arc::new(Page {
            fields: std::mem::take(&mut self.fields).into_boxed_slice(),
            indices: std::mem::take(&mut self.indices).into_boxed_slice(),
        });
        let mut start = 0;
        let first = rows.len() - self.lengths.len();
        for (row, len) in rows[first..].iter_mut().zip(self.lengths.drain(..)) {
            row.attributes = TransactionAttributes(Storage::Indexed {
                page: page.clone(),
                start,
                len,
            });
            start += len;
        }
        self.lookup.clear();
    }
}

fn same_value(a: &AttributeValue, b: &AttributeValue) -> bool {
    match (a, b) {
        (AttributeValue::Shared(a), AttributeValue::Shared(b)) => a.ptr_eq(b),
        _ => a == b,
    }
}

// Only intern values with inexpensive, exact equality. Shared graphs retain identity.
fn fingerprint(field: &TransactionAttribute) -> Option<u64> {
    let mut hash = DefaultHasher::new();
    field.key.hash(&mut hash);
    std::mem::discriminant(&field.value).hash(&mut hash);
    match &field.value {
        AttributeValue::Text(s) => s.hash(&mut hash),
        AttributeValue::U64(n) | AttributeValue::Time(n) | AttributeValue::Pointer(n) => {
            n.hash(&mut hash);
        }
        AttributeValue::I64(n) => n.hash(&mut hash),
        AttributeValue::Enum { value, name } => (value, name).hash(&mut hash),
        AttributeValue::Shared(s) => s.as_ptr().hash(&mut hash),
        AttributeValue::Bool(b) => b.hash(&mut hash),
        AttributeValue::Null => {}
        _ => return None,
    }
    Some(hash.finish())
}
