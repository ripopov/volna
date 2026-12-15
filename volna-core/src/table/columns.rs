//! Column identity, visibility and order for transaction and signal tables.

use crate::clock::{ClockTimeline, CycleReadout};
use volna_trace::data::loaded_tracks::GeneratorRows;
use volna_trace::data::transactions::{
    AttributeSummary, AttributeType, AttributeValue, Transaction, TransactionAttribute,
    TransactionAttributes,
};

#[derive(Clone, Copy)]
pub(super) enum CellValue<'a> {
    Missing,
    Number(u64),
    Time(u64),
    Text(&'a str),
    Attribute(&'a AttributeValue),
    Attributes(&'a TransactionAttributes),
}

impl CellValue<'_> {
    pub fn native_integer(self) -> Option<u64> {
        match self {
            Self::Number(v) => Some(v),
            Self::Attribute(AttributeValue::U64(v) | AttributeValue::Pointer(v)) => Some(*v),
            Self::Attribute(AttributeValue::I64(v)) => Some(*v as u64),
            _ => None,
        }
    }
}

pub(super) fn attributes(
    items: &TransactionAttributes,
) -> impl Iterator<Item = &TransactionAttribute> + Clone {
    items.iter().filter(|a| a.key != "vtr.label")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransactionColumn {
    Label,
    Begin,
    Duration,
    End,
    Id,
    Status,
    Attributes,
    Attribute(String),
    Member { path: Vec<String>, name: String },
}

pub enum ColumnRef<'a> {
    Registered(usize),
    Available(&'a TransactionColumn),
}

pub struct ColumnPreview<'a> {
    pub title: String,
    pub value: String,
    pub attribute: Option<&'a AttributeSummary>,
}

impl TransactionColumn {
    pub const ALL: [Self; 7] = [
        Self::Label,
        Self::Begin,
        Self::Duration,
        Self::End,
        Self::Id,
        Self::Status,
        Self::Attributes,
    ];
    pub const DEFAULT: [Self; 5] = [
        Self::Label,
        Self::Id,
        Self::Begin,
        Self::Duration,
        Self::Status,
    ];

    #[must_use]
    pub fn member(path: Vec<String>) -> Self {
        let name = path.join(".");
        Self::Member { path, name }
    }

    pub fn attribute_key(&self) -> Option<&str> {
        match self {
            Self::Label => Some("vtr.label"),
            Self::Attribute(key) => Some(key),
            Self::Member { path, .. } => path.first().map(String::as_str),
            _ => None,
        }
    }

    #[must_use]
    pub fn attribute<'a>(&self, tx: &'a Transaction) -> Option<&'a AttributeValue> {
        let key = self.attribute_key()?;
        let mut value = &tx.attributes.iter().find(|a| a.key == key)?.value;
        if let Self::Member { path, .. } = self {
            for part in &path[1..] {
                let AttributeValue::Map(fields) = value.resolved() else {
                    return None;
                };
                value = &fields.iter().find(|(key, _)| key == part)?.1;
            }
        }
        Some(value.resolved())
    }

    pub(super) fn filter_type(&self, generator: &GeneratorRows) -> AttributeType {
        match self {
            Self::Begin | Self::Duration | Self::End => AttributeType::Time,
            Self::Id => AttributeType::U64,
            Self::Status => AttributeType::Text,
            // A member's type can vary even when its parent is always a map.
            Self::Attributes | Self::Member { .. } => AttributeType::Mixed,
            Self::Label | Self::Attribute(_) => self
                .summary(generator)
                .map_or(AttributeType::Mixed, |entry| entry.value_type),
        }
    }

    pub(super) fn summary<'a>(&self, generator: &'a GeneratorRows) -> Option<&'a AttributeSummary> {
        let key = self.attribute_key()?;
        let catalogue = generator.attribute_catalogue();
        let index = catalogue
            .binary_search_by_key(&key, |a| a.key.as_str())
            .ok()?;
        Some(&catalogue[index])
    }

    pub(super) fn example<'a>(&self, generator: &'a GeneratorRows) -> Option<&'a AttributeValue> {
        let entry = self.summary(generator)?;
        if entry.value_type == AttributeType::Mixed {
            return None;
        }
        self.attribute(generator.transactions().get(entry.example_row)?)
    }

    pub(super) fn clock_value(
        &self,
        tx: &Transaction,
        clock: &ClockTimeline,
    ) -> Option<CycleReadout> {
        let time = match self {
            Self::Begin => tx.begin,
            _ if tx.status == vtr::Status::Open => return None,
            Self::End => tx.end,
            Self::Duration => return CycleReadout::elapsed(clock, tx.begin, tx.end),
            _ => return None,
        };
        let at = clock.cycle_at(time)?;
        Some(CycleReadout::Position(at.cycle as i64, at))
    }

    pub(super) fn value<'a>(&self, tx: &'a Transaction) -> CellValue<'a> {
        match self {
            Self::Label | Self::Attribute(_) | Self::Member { .. } => self
                .attribute(tx)
                .map_or(CellValue::Missing, CellValue::Attribute),
            Self::Begin => CellValue::Time(tx.begin),
            Self::End | Self::Duration if tx.status == vtr::Status::Open => CellValue::Missing,
            Self::End => CellValue::Time(tx.end),
            Self::Duration => CellValue::Time(tx.end.saturating_sub(tx.begin)),
            Self::Id => CellValue::Number(tx.id.0),
            Self::Status => CellValue::Text(crate::data::text::status_name(tx.status)),
            Self::Attributes => CellValue::Attributes(&tx.attributes),
        }
    }

    pub(super) fn canonical(self) -> Self {
        match self {
            Self::Attribute(key) if key == "vtr.label" => Self::Label,
            column => column,
        }
    }

    #[must_use]
    pub fn title(&self) -> &str {
        match self {
            Self::Label => "Label",
            Self::Begin => "Begin",
            Self::Duration => "Duration",
            Self::End => "End",
            Self::Id => "ID",
            Self::Status => "Status",
            Self::Attributes => "Attributes · preview",
            Self::Attribute(key) => key,
            Self::Member { name, .. } => name,
        }
    }
    #[must_use]
    pub fn width(&self) -> f32 {
        match self {
            Self::Label => 210.0,
            Self::Begin | Self::End => 120.0,
            Self::Duration => 105.0,
            Self::Id => 116.0,
            Self::Status => 90.0,
            Self::Attributes => 360.0,
            Self::Attribute(_) | Self::Member { .. } => 160.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransactionColumns {
    entries: Vec<(TransactionColumn, bool)>,
    order: Vec<usize>,
}

impl Default for TransactionColumns {
    fn default() -> Self {
        Self {
            entries: TransactionColumn::ALL
                .into_iter()
                .map(|column| {
                    let visible = TransactionColumn::DEFAULT.contains(&column);
                    (column, visible)
                })
                .collect(),
            order: [
                TransactionColumn::Label,
                TransactionColumn::Id,
                TransactionColumn::Begin,
                TransactionColumn::End,
                TransactionColumn::Duration,
                TransactionColumn::Status,
                TransactionColumn::Attributes,
            ]
            .into_iter()
            .map(|column| {
                TransactionColumn::ALL
                    .iter()
                    .position(|c| *c == column)
                    .expect("built-in column")
            })
            .collect(),
        }
    }
}

impl TransactionColumns {
    pub(super) fn unlabeled() -> Self {
        let mut columns = Self::default();
        columns.toggle(TransactionColumn::Label);
        columns.toggle(TransactionColumn::End);
        columns
    }

    pub(super) fn logs() -> Self {
        let mut columns = Self::default();
        columns.order = (0..columns.entries.len()).collect();
        for (_, visible) in &mut columns.entries {
            *visible = false;
        }
        columns.toggle(TransactionColumn::Begin);
        columns.toggle(TransactionColumn::Attribute("log.severity".into()));
        columns.toggle(TransactionColumn::Attribute("log.message".into()));
        columns
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    #[must_use]
    pub fn column(&self, index: usize) -> Option<&TransactionColumn> {
        self.entries.get(index).map(|(column, _)| column)
    }
    #[must_use]
    pub fn visible(&self, column: &TransactionColumn) -> bool {
        self.entries
            .iter()
            .any(|(c, visible)| c == column && *visible)
    }
    pub fn iter(&self) -> impl Iterator<Item = (usize, &TransactionColumn, bool)> {
        self.order.iter().map(|&index| {
            let (column, visible) = &self.entries[index];
            (index, column, *visible)
        })
    }
    pub(super) fn register(&mut self, column: TransactionColumn) -> bool {
        let column = column.canonical();
        if self.entries.iter().any(|(c, _)| *c == column) {
            return false;
        }
        self.insert(column, false);
        true
    }
    fn insert(&mut self, column: TransactionColumn, visible: bool) {
        let index = self.entries.len();
        self.entries.push((column, visible));
        let before = self
            .order
            .iter()
            .position(|&i| self.entries[i].0 == TransactionColumn::Attributes)
            .unwrap_or(self.order.len());
        self.order.insert(before, index);
    }
    fn toggle(&mut self, column: TransactionColumn) -> bool {
        let column = column.canonical();
        if let Some(index) = self.entries.iter().position(|(c, _)| c == &column) {
            if self.entries[index].1 && self.entries.iter().filter(|(_, v)| *v).count() == 1 {
                return false;
            }
            self.entries[index].1 = !self.entries[index].1;
        } else {
            self.insert(column, true);
        }
        true
    }
    pub fn move_before(&mut self, source: usize, before: Option<usize>) -> bool {
        if before == Some(source) || source >= self.len() || before.is_some_and(|i| i >= self.len())
        {
            return false;
        }
        self.order.retain(|&i| i != source);
        let position = before.map_or(self.order.len(), |before| {
            self.order
                .iter()
                .position(|&i| i == before)
                .expect("column order")
        });
        self.order.insert(position, source);
        true
    }
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(TransactionColumn, bool)>()
            + self.order.capacity() * std::mem::size_of::<usize>()
            + self
                .entries
                .iter()
                .map(|(column, _)| match column {
                    TransactionColumn::Attribute(key) => key.capacity(),
                    TransactionColumn::Member { path, name } => {
                        name.capacity()
                            + path.capacity() * std::mem::size_of::<String>()
                            + path.iter().map(String::capacity).sum::<usize>()
                    }
                    _ => 0,
                })
                .sum::<usize>()
    }
    #[must_use]
    pub fn validate(&self) -> bool {
        let n = self.len();
        n >= TransactionColumn::ALL.len()
            && self.order.len() == n
            && (0..n).all(|i| self.order.iter().filter(|&&j| j == i).count() == 1)
            && self.entries.iter().any(|(_, visible)| *visible)
            && self.entries.iter().enumerate().all(|(i, (column, _))| {
                if i < TransactionColumn::ALL.len() {
                    column == &TransactionColumn::ALL[i]
                } else {
                    let valid = match column {
                        TransactionColumn::Attribute(key) => key != "vtr.label",
                        TransactionColumn::Member { path, name } => {
                            path.len() >= 2 && path.join(".") == *name
                        }
                        _ => false,
                    };
                    valid && !self.entries[..i].iter().any(|(c, _)| c == column)
                }
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ColumnSet {
    Transactions(TransactionColumns),
    Signals { time: bool, visible: Vec<bool> },
}

impl ColumnSet {
    #[must_use]
    pub fn transactions_default() -> Self {
        Self::Transactions(TransactionColumns::default())
    }
    #[must_use]
    pub fn signals(count: usize) -> Self {
        Self::Signals {
            time: true,
            visible: vec![true; count],
        }
    }
    #[must_use]
    pub fn is_visible(&self, index: usize) -> bool {
        match self {
            Self::Transactions(columns) => columns
                .entries
                .get(index)
                .is_some_and(|(_, visible)| *visible),
            Self::Signals { time, visible } => {
                if index == 0 {
                    *time
                } else {
                    visible.get(index - 1).copied().unwrap_or(false)
                }
            }
        }
    }
    pub(super) fn set_visibility(&mut self, shown: &[bool]) {
        debug_assert_eq!(shown.len(), self.len());
        debug_assert!(shown.contains(&true));
        match self {
            Self::Transactions(columns) => {
                for ((_, visible), &show) in columns.entries.iter_mut().zip(shown) {
                    *visible = show;
                }
            }
            Self::Signals { time, visible } => {
                *time = shown[0];
                visible.copy_from_slice(&shown[1..]);
            }
        }
    }

    /// Source indices of visible columns in display order.
    pub fn visible_indices(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len()).filter_map(|position| match self {
            Self::Transactions(columns) => {
                let index = columns.order[position];
                columns.entries[index].1.then_some(index)
            }
            Self::Signals { time, visible } => {
                let show = if position == 0 {
                    *time
                } else {
                    visible[position - 1]
                };
                show.then_some(position)
            }
        })
    }
    #[must_use]
    pub fn transaction_visible(&self, column: TransactionColumn) -> bool {
        matches!(self, Self::Transactions(columns) if columns.visible(&column.canonical()))
    }
    pub fn toggle_transaction(&mut self, column: TransactionColumn) -> bool {
        match self {
            Self::Transactions(columns) => columns.toggle(column),
            Self::Signals { .. } => false,
        }
    }
    pub fn move_transaction(&mut self, source: usize, before: Option<usize>) -> bool {
        match self {
            Self::Transactions(columns) => columns.move_before(source, before),
            Self::Signals { .. } => false,
        }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Transactions(columns) => columns.len(),
            Self::Signals { visible, .. } => visible.len() + 1,
        }
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[must_use]
    pub fn bytes(&self) -> usize {
        match self {
            Self::Transactions(columns) => columns.bytes(),
            Self::Signals { visible, .. } => visible.capacity(),
        }
    }
    pub fn toggle_signal(&mut self, index: usize) -> bool {
        let Self::Signals { time, visible } = self else {
            return false;
        };
        if index == 0 {
            if !visible.iter().any(|v| *v) {
                return false;
            }
            *time = !*time;
        } else if index - 1 < visible.len() {
            let only_data_column = !*time && visible.iter().filter(|v| **v).count() == 1;
            let value = &mut visible[index - 1];
            if *value && only_data_column {
                return false;
            }
            *value = !*value;
        } else {
            return false;
        }
        true
    }
    pub fn reset(&mut self) {
        match self {
            Self::Transactions(columns) => *columns = TransactionColumns::default(),
            Self::Signals { time, visible } => {
                *time = true;
                visible.fill(true);
            }
        }
    }
}
