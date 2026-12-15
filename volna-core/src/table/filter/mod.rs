//! Compiled column predicates over borrowed values and linked clock timelines.

pub(in crate::table) mod index;
mod input;
mod number;

use super::{
    columns::{CellValue, TransactionColumn},
    format::{ColumnFormat, TableFormats},
    sort::Source,
};
use crate::clock::ClockTimeline;
use crate::data::{text::Radix, translator::Translators};
use anyhow::{Context, Result, ensure};
use input::Input;
use number::Expression;
use regex::{Regex, RegexBuilder};
use std::fmt::Write;
use std::sync::Arc;
use volna_trace::data::value_view::LogicView;
use volna_trace::data::{transactions::AttributeValue, value_view::ValueView};

pub const MAX_QUERY_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterMode {
    #[default]
    Contains,
    Exact,
    Wildcard,
    Fuzzy,
    Regex,
    Expression,
    RawExact,
}
impl FilterMode {
    pub const ALL: [Self; 7] = [
        Self::Contains,
        Self::Exact,
        Self::Wildcard,
        Self::Fuzzy,
        Self::Regex,
        Self::Expression,
        Self::RawExact,
    ];
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Contains => "Contains",
            Self::Exact => "Exact",
            Self::Wildcard => "Wildcard",
            Self::Fuzzy => "Fuzzy subsequence",
            Self::Regex => "Regular expression",
            Self::Expression => "Numeric expression",
            Self::RawExact => "Exact bits or bytes",
        }
    }
    #[must_use]
    pub fn badge(self) -> &'static str {
        match self {
            Self::Contains => "Aa",
            Self::Exact => "=",
            Self::Wildcard => "*",
            Self::Fuzzy => "~",
            Self::Regex => ".*",
            Self::Expression => "#",
            Self::RawExact => "01",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Missing {
    #[default]
    Exclude,
    Include,
    Only,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ColumnFilter {
    pub query: String,
    pub mode: FilterMode,
    pub case_sensitive: bool,
    pub missing: Missing,
}
impl ColumnFilter {
    #[must_use]
    pub fn active(&self) -> bool {
        !self.query.is_empty() || self.missing == Missing::Only
    }

    pub(super) fn missing_only() -> Self {
        Self {
            missing: Missing::Only,
            ..Self::default()
        }
    }

    pub(super) fn numeric(query: String) -> Self {
        Self {
            mode: FilterMode::Expression,
            query,
            ..Self::default()
        }
    }

    pub(super) fn exact_cell(value: CellValue<'_>, format: &ColumnFormat<'_>) -> Option<Self> {
        let query = match value {
            CellValue::Missing | CellValue::Attribute(AttributeValue::Null) => {
                return Some(Self::missing_only());
            }
            _ if value.native_integer().is_some() => format.cell(value, MAX_QUERY_BYTES, None).text,
            CellValue::Time(v) => v.to_string(),
            CellValue::Attribute(AttributeValue::Time(v)) => v.to_string(),
            CellValue::Text(v) => return Self::literal(v),
            CellValue::Attribute(AttributeValue::Text(text)) => return Self::literal(text),
            CellValue::Attribute(AttributeValue::Enum { .. } | AttributeValue::Bool(_)) => {
                let rendered = format.cell(value, MAX_QUERY_BYTES, None);
                if rendered.truncated {
                    return None;
                }
                return Self::literal(&rendered.text);
            }
            CellValue::Attribute(AttributeValue::Fixed { raw, scale }) => format!("{raw}e{scale}"),
            CellValue::Attribute(AttributeValue::UFixed { raw, scale }) => format!("{raw}e{scale}"),
            CellValue::Attribute(AttributeValue::F64(v)) if v.is_finite() => format!("{v:?}"),
            CellValue::Attribute(AttributeValue::Logic {
                width,
                states,
                data,
            }) => {
                return Self::exact_signal(ValueView::Logic(LogicView::packed_lsb(
                    *width, *states, data,
                )));
            }
            CellValue::Attribute(AttributeValue::Bytes(bytes)) => {
                return Self::exact_signal(ValueView::Bytes(bytes.as_slice().into()));
            }
            _ => return None,
        };
        Some(Self::numeric(query))
    }

    fn literal(text: &str) -> Option<Self> {
        if text.is_empty() || text.len() > MAX_QUERY_BYTES {
            return None;
        }
        Some(Self {
            mode: FilterMode::Exact,
            query: text.into(),
            case_sensitive: true,
            ..Self::default()
        })
    }

    fn raw(query: String) -> Option<Self> {
        (!query.is_empty()).then_some(Self {
            mode: FilterMode::RawExact,
            query,
            ..Self::default()
        })
    }

    pub(super) fn exact_signal(value: ValueView<'_>) -> Option<Self> {
        match value {
            ValueView::Unavailable => Some(Self::missing_only()),
            ValueView::Text(t) => Self::literal(t.as_ref()),
            ValueView::Real(v) if v.is_finite() => Some(Self::numeric(format!("{v:?}"))),
            ValueView::Logic(bits) if bits.width <= MAX_QUERY_BYTES => {
                let text: String = (0..bits.width).map(|i| char::from(bits.bit(i))).collect();
                Self::raw(text)
            }
            ValueView::Bytes(bytes) if bytes.len() <= MAX_QUERY_BYTES / 2 => {
                let mut text = String::new();
                for b in bytes.as_ref() {
                    write!(text, "{b:02x}").ok()?;
                }
                Self::raw(text)
            }
            _ => None,
        }
    }
}

pub(in crate::table) fn same_filters(
    a: &[Option<ColumnFilter>],
    b: &[Option<ColumnFilter>],
) -> bool {
    (0..a.len().max(b.len()))
        .all(|i| a.get(i).and_then(Option::as_ref) == b.get(i).and_then(Option::as_ref))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::table) enum Column {
    Transaction(TransactionColumn, usize),
    Signal { index: usize, name: String },
    Time,
}

impl Column {
    pub(super) fn index(&self) -> usize {
        match self {
            Self::Transaction(_, i) => *i,
            Self::Signal { index, .. } => index + 1,
            Self::Time => 0,
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::Transaction(column, _) => column.title(),
            Self::Signal { name, .. } => name,
            Self::Time => "Time",
        }
    }

    fn is_time(&self, source: &Source) -> bool {
        match self {
            Self::Time
            | Self::Transaction(
                TransactionColumn::Begin | TransactionColumn::End | TransactionColumn::Duration,
                _,
            ) => true,
            Self::Transaction(
                field @ (TransactionColumn::Attribute(_) | TransactionColumn::Member { .. }),
                _,
            ) => match source {
                Source::Generator(generator, _) => field
                    .example(generator)
                    .is_some_and(|v| matches!(v.resolved(), AttributeValue::Time(_))),
                Source::Signals { .. } => false,
            },
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Search {
    pub text: String,
    pub columns: Vec<Column>,
}

#[derive(Clone)]
pub(super) struct ClockColumns {
    pub timeline: Arc<ClockTimeline>,
    pub begin: bool,
    pub end: bool,
    pub duration: bool,
}

impl PartialEq for ClockColumns {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.timeline, &other.timeline)
            && self.begin == other.begin
            && self.end == other.end
            && self.duration == other.duration
    }
}

pub(super) struct QueryFormat {
    pub clock: Option<ClockColumns>,
    pub formats: TableFormats,
    pub translators: Translators,
}

impl QueryFormat {
    #[cfg(test)]
    pub fn test() -> Self {
        Self {
            clock: None,
            formats: TableFormats::new(0),
            translators: Translators::builtin(),
        }
    }
}

struct Rule<'a> {
    input: Input<'a>,
    predicate: Predicate,
}

pub(super) struct SearchProgram<'a> {
    inputs: Vec<Input<'a>>,
    predicate: Predicate,
}

impl Search {
    pub fn compile<'a>(
        &self,
        source: &Source,
        display: &'a QueryFormat,
    ) -> Result<Option<SearchProgram<'a>>> {
        if self.text.is_empty() {
            return Ok(None);
        }
        let mut predicate = Predicate::compile(
            &ColumnFilter {
                query: self.text.clone(),
                ..Default::default()
            },
            None,
            Radix::Dec,
            false,
        )?;
        predicate.visible_only = true;
        Ok(Some(SearchProgram {
            inputs: self
                .columns
                .iter()
                .map(|column| Input::new(column, source, display))
                .collect(),
            predicate,
        }))
    }
}

impl SearchProgram<'_> {
    pub fn matches(&mut self, source: &Source, row: u64, scratch: &mut String) -> bool {
        self.inputs
            .iter_mut()
            .any(|input| input.matches(&self.predicate, source, row, scratch))
    }
}

pub(in crate::table) struct Program<'a>(Vec<Rule<'a>>);
impl<'a> Program<'a> {
    pub fn compile(
        filters: &[(Column, ColumnFilter)],
        unit: &crate::trace::Unit,
        source: &Source,
        display: &'a QueryFormat,
    ) -> Result<Self> {
        let mut predicates = filters
            .iter()
            .map(|(column, filter)| {
                let mut input = Input::new(column, source, display);
                let predicate = Predicate::compile(
                    filter,
                    column.is_time(source).then_some(unit),
                    input.radix(),
                    input.mixed,
                )
                .with_context(|| format!("{} filter", column.title()))?;
                if predicate
                    .expression(false)
                    .is_some_and(Expression::ticks_only)
                {
                    input.clock = None;
                }
                Ok(Rule { input, predicate })
            })
            .collect::<Result<Vec<_>>>()?;
        predicates.sort_by_key(|rule| !matches!(rule.predicate.matcher, Matcher::Numeric(_)));
        Ok(Self(predicates))
    }

    pub fn matches(&mut self, source: &Source, row: u64, scratch: &mut String) -> bool {
        self.0
            .iter_mut()
            .all(|rule| rule.input.matches(&rule.predicate, source, row, scratch))
    }
}

enum Matcher {
    Text(Regex),
    Fuzzy(Vec<char>, bool),
    Numeric(Numeric),
    RawExact(String),
    Any,
}
enum Numeric {
    Single(Expression),
    Mixed {
        decimal: Option<Expression>,
        vector: Option<Expression>,
    },
}

struct Predicate {
    matcher: Matcher,
    missing: Missing,
    visible_only: bool,
}
impl Predicate {
    fn compile(
        filter: &ColumnFilter,
        unit: Option<&crate::trace::Unit>,
        radix: Radix,
        mixed: bool,
    ) -> Result<Self> {
        ensure!(
            filter.query.len() <= MAX_QUERY_BYTES,
            "Filter exceeds {MAX_QUERY_BYTES} bytes"
        );
        let matcher = if filter.missing == Missing::Only || filter.query.is_empty() {
            Matcher::Any
        } else if filter.mode == FilterMode::Expression {
            let compile = |base| Expression::compile_radix(&filter.query, unit, base);
            // A mixed field can show both decimal real values and radix-formatted vectors.
            // Compile once per applicable base, never while scanning rows.
            Matcher::Numeric(if mixed && radix != Radix::Dec {
                let decimal = compile(Radix::Dec).ok();
                let vector = compile(radix);
                let vector = if decimal.is_none() {
                    Some(vector?)
                } else {
                    vector.ok()
                };
                Numeric::Mixed { decimal, vector }
            } else {
                Numeric::Single(compile(radix)?)
            })
        } else if filter.mode == FilterMode::RawExact {
            Matcher::RawExact(filter.query.clone())
        } else if filter.mode == FilterMode::Fuzzy {
            Matcher::Fuzzy(
                if filter.case_sensitive {
                    filter.query.chars().collect()
                } else {
                    filter.query.chars().flat_map(char::to_lowercase).collect()
                },
                filter.case_sensitive,
            )
        } else {
            let escaped = regex::escape(&filter.query);
            let pattern = match filter.mode {
                FilterMode::Contains => escaped,
                FilterMode::Exact => format!("\\A{escaped}\\z"),
                FilterMode::Wildcard => wildcard(&filter.query)?,
                FilterMode::Regex => filter.query.clone(),
                _ => unreachable!(),
            };
            Matcher::Text(
                RegexBuilder::new(&pattern)
                    .case_insensitive(!filter.case_sensitive)
                    .size_limit(1024 * 1024)
                    .dfa_size_limit(256 * 1024)
                    .build()?,
            )
        };
        Ok(Self {
            matcher,
            missing: filter.missing,
            visible_only: false,
        })
    }
    fn matches_text(&self) -> bool {
        matches!(self.matcher, Matcher::Text(_) | Matcher::Fuzzy(..))
    }

    fn missing(&self) -> bool {
        self.missing != Missing::Exclude
    }
    fn text(&self, value: &str) -> bool {
        if self.missing == Missing::Only {
            return false;
        }
        match &self.matcher {
            Matcher::Text(regex) => regex.is_match(value),
            Matcher::Fuzzy(query, case_sensitive) => {
                fn subsequence(query: &[char], mut input: impl Iterator<Item = char>) -> bool {
                    query.iter().all(|&needle| input.any(|ch| ch == needle))
                }
                if *case_sensitive {
                    subsequence(query, value.chars())
                } else {
                    subsequence(query, value.chars().flat_map(char::to_lowercase))
                }
            }
            Matcher::Any => true,
            Matcher::Numeric(_) | Matcher::RawExact(_) => false,
        }
    }
    fn expression(&self, vector_value: bool) -> Option<&Expression> {
        match &self.matcher {
            Matcher::Numeric(Numeric::Single(expr)) => Some(expr),
            Matcher::Numeric(Numeric::Mixed { decimal, vector }) => {
                if vector_value {
                    vector.as_ref()
                } else {
                    decimal.as_ref()
                }
            }
            _ => None,
        }
    }
}

fn wildcard(query: &str) -> Result<String> {
    let mut pattern = String::from("\\A(?s:");
    let mut chars = query.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '\\' => {
                let ch = chars
                    .next()
                    .context("A wildcard escape needs a following character")?;
                pattern.push_str(&regex::escape(&ch.to_string()));
            }
            _ => pattern.push_str(&regex::escape(&ch.to_string())),
        }
    }
    pattern.push_str(")\\z");
    Ok(pattern)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn predicate(mode: FilterMode, query: &str) -> Predicate {
        Predicate::compile(
            &ColumnFilter {
                mode,
                query: query.into(),
                ..Default::default()
            },
            None,
            Radix::Dec,
            false,
        )
        .unwrap()
    }
    #[test]
    fn signal_scans_reuse_samples_and_report_the_declaration_name() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use volna_trace::data::{Bit, SignalHistory, SignalShape, WaveValue};
        struct History(Arc<AtomicUsize>);
        impl SignalHistory for History {
            fn shape(&self) -> SignalShape {
                SignalShape::Text
            }
            fn len(&self) -> usize {
                10_000
            }
            fn time(&self, i: usize) -> u64 {
                self.0.fetch_add(1, Ordering::Relaxed);
                i as u64
            }
            fn value(&self, _: Option<usize>) -> WaveValue {
                panic!("filter must borrow values")
            }
            fn bit(&self, _: Option<usize>) -> Bit {
                Bit::Other
            }
            fn value_view(&self, _: Option<usize>) -> ValueView<'_> {
                ValueView::Text("match".into())
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let source = Source::Signals {
            histories: vec![Arc::new(History(reads.clone()))],
            axis: None,
            _reservation: None,
        };
        let column = Column::Signal {
            index: 0,
            name: "cpu.request_state".into(),
        };
        let unit = crate::trace::Unit {
            timescale: -9,
            name: None,
        };
        let display = QueryFormat::test();
        let mut program = Program::compile(
            &[(
                column.clone(),
                ColumnFilter {
                    query: "match".into(),
                    ..Default::default()
                },
            )],
            &unit,
            &source,
            &display,
        )
        .unwrap();
        let mut scratch = String::new();
        for row in 0..10_000 {
            assert!(program.matches(&source, row, &mut scratch));
        }
        assert!(
            reads.load(Ordering::Relaxed) < 80_000,
            "a sequential scan must not binary-search the entire history per row"
        );
        let error = Program::compile(
            &[(
                column,
                ColumnFilter {
                    query: "[".into(),
                    mode: FilterMode::Regex,
                    ..Default::default()
                },
            )],
            &unit,
            &source,
            &display,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("cpu.request_state"));
    }

    #[test]
    fn text_modes_are_literal_anchored_unicode_and_bounded() {
        assert!(predicate(FilterMode::Contains, "a.b").text("A.B suffix"));
        assert!(!predicate(FilterMode::Contains, "a.b").text("axb"));
        assert!(predicate(FilterMode::Wildcard, r"load\?*ö").text("LOAD?abcÖ"));
        assert!(!predicate(FilterMode::Wildcard, "load?").text("reloadX"));
        assert!(predicate(FilterMode::Fuzzy, "cLm").text("cache_load_miss"));
        assert!(!predicate(FilterMode::Exact, "load").text("load_more"));
        assert!(predicate(FilterMode::Regex, "^(load|store)$").text("store"));
        assert!(
            Predicate::compile(
                &ColumnFilter {
                    mode: FilterMode::Regex,
                    query: "[".into(),
                    ..Default::default()
                },
                None,
                Radix::Dec,
                false
            )
            .is_err()
        );
    }
}
