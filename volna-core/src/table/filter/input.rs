//! Read a query column using the same translators and clock readouts as the table.

use super::{Column, MAX_QUERY_BYTES, Matcher, Missing, Predicate, QueryFormat, number::Number};
use crate::clock::{ClockTimeline, CycleReadout};
use crate::data::{
    loaded_tracks::LoadedGenerator,
    text::{NULL_TEXT, Radix},
    translator::{NumericKind, Translator},
};
use crate::table::{
    columns::{CellValue, TransactionColumn, attributes},
    format::{self, ColumnFormat, INTEGER_SHAPE},
    sort::Source,
};
use std::fmt::Write;
use std::sync::Arc;
use volna_trace::data::{
    SignalShape,
    transactions::{AttributeType, AttributeValue},
    value_view::{LogicView, ValueView},
};

impl TransactionColumn {
    // Mixed fields need a radix for integer leaves and decimal parsing for other values.
    pub(in crate::table) fn filter_shape(
        &self,
        generator: &LoadedGenerator,
    ) -> (Option<SignalShape>, bool) {
        match self.filter_type(generator) {
            AttributeType::I64 | AttributeType::U64 | AttributeType::Pointer => {
                (Some(INTEGER_SHAPE), false)
            }
            AttributeType::Logic
            | AttributeType::List
            | AttributeType::Map
            | AttributeType::Mixed => (Some(INTEGER_SHAPE), true),
            _ => (None, false),
        }
    }
}

pub(super) struct Input<'a> {
    format: ColumnFormat<'a>,
    translator: Option<Arc<dyn Translator>>,
    pub(super) mixed: bool,
    pub(super) clock: Option<&'a ClockTimeline>,
    column: Column,
    sample_hint: Option<usize>,
}

impl<'a> Input<'a> {
    pub(super) fn new(column: &Column, source: &Source, display: &'a QueryFormat) -> Self {
        let clock = display.clock.as_ref().filter(|c| match column {
            Column::Transaction(TransactionColumn::Begin, _) => c.begin,
            Column::Transaction(TransactionColumn::End, _) => c.end,
            Column::Transaction(TransactionColumn::Duration, _) => c.duration,
            _ => false,
        });
        let (shape, mixed) = match (column, source) {
            (Column::Transaction(field, _), Source::Generator(generator, _)) => {
                field.filter_shape(generator)
            }
            (Column::Signal { index, .. }, Source::Signals { histories, .. }) => {
                (Some(histories[*index].shape()), false)
            }
            _ => (None, false),
        };
        let format = display.formats.column(&display.translators, column.index());
        Self {
            translator: shape.map(|s| format.translator(s)),
            format,
            mixed,
            column: column.clone(),
            clock: clock.map(|c| c.timeline.as_ref()),
            sample_hint: None,
        }
    }

    pub(super) fn radix(&self) -> Radix {
        match self.translator.as_ref().map(|t| t.prefix()) {
            Some("0x") => Radix::Hex,
            Some("0b") => Radix::Bin,
            _ => Radix::Dec,
        }
    }

    pub(super) fn matches(
        &mut self,
        predicate: &Predicate,
        source: &Source,
        row: u64,
        scratch: &mut String,
    ) -> bool {
        match (source, &self.column) {
            (Source::Generator(g, _), Column::Transaction(column, _)) => {
                let tx = &g.transactions()[row as usize];
                if let Some(clock) = self.clock {
                    let value = column.clock_value(tx, clock);
                    if let Some(expression) = predicate.expression(false)
                        && let CellValue::Time(ticks) = column.value(tx)
                    {
                        return expression.matches_clock(
                            value.map(CycleReadout::hundredths),
                            ticks,
                            predicate.missing(),
                        );
                    }
                    let Some(value) = value else {
                        return predicate.missing();
                    };
                    scratch.clear();
                    write!(scratch, "{value}").expect("String write");
                    return predicate.text(scratch);
                }
                self.matches_cell(predicate, column.value(tx), scratch)
            }
            (Source::Signals { histories, .. }, Column::Signal { index, .. }) => {
                let history = &histories[*index];
                let time = source.time(row);
                let sample = history.index_at_hint(time, self.sample_hint.unwrap_or(0));
                self.sample_hint = sample;
                let Some(sample) = sample else {
                    return predicate.missing();
                };
                let value = history.value_view(Some(sample));
                predicate.signal(value, self.translator.as_deref().expect("signal format"))
            }
            (Source::Signals { .. }, Column::Time) => predicate.time(source.time(row), scratch),
            _ => false,
        }
    }

    fn matches_cell(
        &self,
        predicate: &Predicate,
        cell: CellValue<'_>,
        scratch: &mut String,
    ) -> bool {
        match cell {
            CellValue::Attribute(AttributeValue::Null) if predicate.visible_only => {
                predicate.text(NULL_TEXT)
            }
            CellValue::Missing | CellValue::Attribute(AttributeValue::Null) => predicate.missing(),
            CellValue::Attributes(items) if attributes(items).next().is_none() => {
                predicate.missing()
            }
            _ if predicate.missing == Missing::Only => false,
            CellValue::Time(t) => predicate.time(t, scratch),
            CellValue::Text(s) => predicate.text(s),
            CellValue::Number(bits) => self.integer(predicate, bits, scratch),
            CellValue::Attribute(value) => self.attribute(predicate, value, scratch),
            CellValue::Attributes(items) => {
                self.displayed(predicate, cell)
                    || (!predicate.visible_only
                        && attributes(items).any(|a| {
                            predicate.text(&a.key)
                                || self.attribute(predicate, a.value.resolved(), scratch)
                        }))
            }
        }
    }

    fn displayed(&self, predicate: &Predicate, cell: CellValue<'_>) -> bool {
        predicate.matches_text()
            && predicate.text(&self.format.cell(cell, MAX_QUERY_BYTES, None).text)
    }

    fn integer(&self, predicate: &Predicate, bits: u64, scratch: &mut String) -> bool {
        let translator = self.translator.as_deref().expect("integer format");
        if predicate.matches_text() {
            scratch.clear();
            translator.write_integer(bits, scratch);
            return predicate.text(scratch);
        }
        let value = if translator.numeric_kind() == Some(NumericKind::Signed) {
            i128::from(bits as i64)
        } else {
            i128::from(bits)
        };
        predicate
            .expression(true)
            .is_some_and(|expr| expr.matches(Number::new(value, 0)))
    }

    fn attribute(
        &self,
        predicate: &Predicate,
        value: &AttributeValue,
        scratch: &mut String,
    ) -> bool {
        if !matches!(value, AttributeValue::List(_) | AttributeValue::Map(_)) {
            return self.scalar(predicate, value, scratch);
        }
        if self.displayed(predicate, CellValue::Attribute(value)) {
            return true;
        }
        if predicate.visible_only {
            return false;
        }
        let mut pending = vec![(None, value)];
        let mut seen = std::collections::HashSet::new();
        while let Some((key, value)) = pending.pop() {
            if key.is_some_and(|key| predicate.text(key)) {
                return true;
            }
            let shared = matches!(value, AttributeValue::Shared(_));
            let value = value.resolved();
            if shared && !seen.insert(std::ptr::from_ref(value)) {
                continue;
            }
            match value {
                AttributeValue::List(values) => {
                    pending.extend(values.iter().rev().map(|value| (None, value)));
                }
                AttributeValue::Map(values) => {
                    pending.extend(
                        values
                            .iter()
                            .rev()
                            .map(|(key, value)| (Some(key.as_str()), value)),
                    );
                }
                value => {
                    if self.scalar(predicate, value, scratch) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn scalar(&self, predicate: &Predicate, value: &AttributeValue, scratch: &mut String) -> bool {
        let cell = CellValue::Attribute(value);
        if let Some(bits) = cell.native_integer() {
            return self.integer(predicate, bits, scratch);
        }
        match value {
            AttributeValue::Text(text) => return predicate.text(text),
            AttributeValue::Logic {
                width,
                states,
                data,
            } => {
                let Some(shape) = format::attribute_shape(value) else {
                    return false;
                };
                let translator = self.format.translator(shape);
                return predicate.signal(
                    ValueView::Logic(LogicView::packed_lsb(*width, *states, data)),
                    translator.as_ref(),
                );
            }
            AttributeValue::Bytes(bytes) => {
                return match &predicate.matcher {
                    Matcher::RawExact(query) => raw_bytes(query, bytes),
                    _ => self.displayed(predicate, cell),
                };
            }
            _ if predicate.matches_text() => return self.displayed(predicate, cell),
            _ => {}
        }
        let Some(expr) = predicate.expression(false) else {
            return false;
        };
        let number = match value {
            AttributeValue::Enum { value, .. } => Number::new(*value, 0),
            AttributeValue::Bool(v) => Number::new(i128::from(*v), 0),
            AttributeValue::Time(v) => Number::new(i128::from(*v), 0),
            AttributeValue::F64(v) => return expr.matches_real(*v),
            AttributeValue::Fixed { raw, scale } => Number::new(i128::from(*raw), *scale),
            AttributeValue::UFixed { raw, scale } => Number::new(i128::from(*raw), *scale),
            _ => return false,
        };
        expr.matches(number)
    }
}

impl Predicate {
    fn time(&self, value: u64, scratch: &mut String) -> bool {
        if let Some(expr) = self.expression(false) {
            return expr.matches(Number::new(i128::from(value), 0));
        }
        scratch.clear();
        write!(scratch, "{value}").expect("String write");
        self.text(scratch)
    }

    fn signal(&self, value: ValueView<'_>, translator: &dyn Translator) -> bool {
        if matches!(value, ValueView::Unavailable) {
            return self.missing();
        }
        if self.missing == Missing::Only {
            return false;
        }
        if let Matcher::RawExact(query) = &self.matcher {
            return match value {
                ValueView::Logic(bits) => raw_bits(query, &bits),
                ValueView::Bytes(bytes) => raw_bytes(query, &bytes),
                _ => false,
            };
        }
        if self.matches_text() {
            return match value {
                ValueView::Text(text) => self.text(&text),
                _ => self.text(&format::translate(translator, &value, MAX_QUERY_BYTES).text),
            };
        }
        let vector = matches!(&value, ValueView::Logic(bits) if bits.width > 1);
        let Some(expr) = self.expression(vector) else {
            return false;
        };
        match &value {
            ValueView::Real(v) => expr.matches_real(*v),
            ValueView::Logic(bits) => match translator.numeric_kind() {
                Some(NumericKind::Float) => translator
                    .numeric(&value)
                    .is_some_and(|v| expr.matches_real(v)),
                kind => logic_number(bits, kind == Some(NumericKind::Signed))
                    .is_some_and(|n| expr.matches(n)),
            },
            _ => false,
        }
    }
}

fn raw_bits(query: &str, bits: &LogicView<'_>) -> bool {
    query.len() == bits.width && query.bytes().enumerate().all(|(i, b)| bits.bit(i) == b)
}

fn raw_bytes(query: &str, bytes: &[u8]) -> bool {
    let (pairs, remainder) = query.as_bytes().as_chunks::<2>();
    remainder.is_empty()
        && pairs.len() == bytes.len()
        && pairs.iter().zip(bytes).all(|(pair, b)| {
            let hex = b"0123456789abcdef";
            pair.eq_ignore_ascii_case(&[hex[(b >> 4) as usize], hex[(b & 15) as usize]])
        })
}

fn logic_number(logic: &LogicView<'_>, signed: bool) -> Option<Number> {
    let mut number = if signed && logic.width > 0 && logic.bit(0) == b'1' {
        -1_i128
    } else {
        0
    };
    for i in 0..logic.width {
        let bit = match logic.bit(i) {
            b'0' => 0,
            b'1' => 1,
            _ => return None,
        };
        number = number.checked_mul(2)?.checked_add(bit)?;
    }
    Some(Number::new(number, 0))
}
