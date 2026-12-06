//! Sampling controls edit explicit captures, leaving saved formulas self-contained.

use super::{
    Editor,
    language::{Syntax, TokenKind},
};
use crate::{
    sampling::{SamplingChoice, SamplingMode},
    trace::Traced,
};
use anyhow::{Result, bail, ensure};
use std::ops::Range;
use volna_trace::data::source::ClockSource;

struct Capture {
    range: Range<usize>,
    trigger: CaptureTrigger,
}

#[derive(PartialEq, Eq)]
enum CaptureTrigger {
    ScopeClock,
    InputChanges,
    Signal(SamplingMode, String),
    Periodic,
}

pub struct SamplingControls {
    pub mode: CaptureMode,
    pub scope_clock: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    Signal(SamplingChoice),
    Unresolved,
    ScopeClock,
    InputChanges,
    Custom,
}

pub(crate) struct ResolvedSampling {
    pub expression: Option<String>,
    pub program: std::sync::Arc<super::Program>,
    pub clock: Option<Traced<ClockSource>>,
}

impl ResolvedSampling {
    pub fn new(doc: &crate::Document, expression: &str, inputs: &[super::Input]) -> Result<Self> {
        let (sampled, mut clock) = default_capture(doc, expression, inputs)?.unzip();
        let program = doc.formula_programs.parse(
            sampled.as_deref().unwrap_or(expression),
            super::input_types(inputs)?,
            super::input_captures(inputs)?,
        )?;
        if clock.is_none() && program.uses_scope_clock() {
            clock = doc.input_clock(program.value_inputs().map(|i| &inputs[i]))?;
            ensure!(
                clock.is_some(),
                "Choose a sampling trigger for inputs without a scope clock."
            );
        }
        Ok(Self {
            expression: sampled,
            program,
            clock,
        })
    }
}

pub(crate) fn default_capture(
    doc: &crate::Document,
    expression: &str,
    inputs: &[super::Input],
) -> Result<Option<(String, Traced<ClockSource>)>> {
    if doc.clocks.is_empty() || expression.contains('@') {
        return Ok(None);
    }
    let parsed = SamplingExpression::parse(expression)?;
    parsed
        .clock(doc, inputs)?
        .map(|clock| Ok((parsed.sample_values("@scope_clock")?, clock)))
        .transpose()
}

pub(crate) struct SamplingExpression {
    syntax: Syntax,
    captures: Vec<Capture>,
    values: Vec<Range<usize>>,
}

impl SamplingExpression {
    pub(crate) fn parse(expression: &str) -> Result<Self> {
        let syntax = Syntax::new(expression);
        let mut tokens = syntax.tokens().iter().peekable();
        let mut captures = Vec::new();
        let mut values = Vec::new();
        while let Some(token) = tokens.next() {
            let text = &expression[token.range.clone()];
            if text != "@" {
                if token.kind == TokenKind::Identifier {
                    values.push(token.range.clone());
                }
                continue;
            }
            let rising = tokens
                .next_if(|t| &expression[t.range.clone()] == "posedge")
                .is_some();
            let Some(trigger) = tokens.next() else {
                bail!("Finish the sampling expression first.")
            };
            let name = &expression[trigger.range.clone()];
            let capture_trigger = match trigger.kind {
                _ if !rising && name == "scope_clock" => CaptureTrigger::ScopeClock,
                _ if !rising && name == "*" => CaptureTrigger::InputChanges,
                TokenKind::Identifier => CaptureTrigger::Signal(
                    if rising {
                        SamplingMode::RisingEdge
                    } else {
                        SamplingMode::ValueChanges
                    },
                    name.into(),
                ),
                TokenKind::Duration if !rising => CaptureTrigger::Periodic,
                _ => bail!(
                    "Edit the explicit sampling expression directly before choosing another sampling signal."
                ),
            };
            ensure!(
                tokens
                    .peek()
                    .is_none_or(|t| &expression[t.range.clone()] != "("),
                "Edit the explicit sampling expression directly before choosing another sampling signal."
            );
            captures.push(Capture {
                range: token.range.start..trigger.range.end,
                trigger: capture_trigger,
            });
        }
        Ok(Self {
            syntax,
            captures,
            values,
        })
    }

    fn uniform_trigger(&self) -> Option<&CaptureTrigger> {
        let first = &self.captures.first()?.trigger;
        self.captures
            .iter()
            .all(|c| &c.trigger == first)
            .then_some(first)
    }

    pub(crate) fn clock(
        &self,
        doc: &crate::Document,
        inputs: &[super::Input],
    ) -> Result<Option<Traced<ClockSource>>> {
        doc.input_clock(inputs.iter().filter(|input| self.uses_value(&input.alias)))
    }

    fn uses_value(&self, alias: &str) -> bool {
        self.values
            .iter()
            .any(|range| &self.syntax.expression()[range.clone()] == alias)
    }

    pub(crate) fn trigger_only(&self, alias: &str) -> bool {
        !self.uses_value(alias)
            && self
                .captures
                .iter()
                .any(|c| matches!(&c.trigger, CaptureTrigger::Signal(_, name) if name == alias))
    }

    pub(crate) fn sample_values(&self, trigger: &str) -> Result<String> {
        let expression = self.syntax.expression();
        let mut targets = self.syntax.measurement_arguments()?;
        if targets.is_empty() {
            targets.push(0..expression.len());
        }
        ensure!(
            targets.windows(2).all(|pair| pair[0].end <= pair[1].start),
            "Measurements require waveform arguments."
        );
        let mut result = expression.to_owned();
        for range in targets.into_iter().rev() {
            let value = &expression[range.clone()];
            let mut edited = value.trim_end().to_owned();
            let mut has_suffix = false;
            for capture in self
                .captures
                .iter()
                .rev()
                .filter(|c| range.contains(&c.range.start))
            {
                let start = capture.range.start - range.start;
                let end = capture.range.end - range.start;
                if end == value.trim_end().len() && !trigger.is_empty() {
                    edited.replace_range(start..end, trigger);
                    has_suffix = true;
                } else {
                    let start = edited[..start].trim_end().len();
                    edited.replace_range(start..end, "");
                }
            }
            if !has_suffix && !trigger.is_empty() {
                let value = edited.trim();
                edited = if self.syntax.is_grouped(range.clone()) {
                    format!("{value} {trigger}")
                } else {
                    format!("({value}) {trigger}")
                };
            }
            result.replace_range(range, &edited);
        }
        Ok(result)
    }
}

impl Editor {
    pub fn sampled_preset(&self, expression: &str, doc: &crate::Document) -> Result<String> {
        if expression.contains('@') || !self.draft.formula.contains('@') {
            return Ok(expression.into());
        }
        let trigger = match self.sampling_controls(doc).mode {
            CaptureMode::Signal(choice) => {
                let Some(input) = self
                    .bindings
                    .iter()
                    .find(|i| i.source.var() == choice.resolve(doc) && i.slice.is_empty())
                else {
                    return Ok(expression.into());
                };
                choice.mode.trigger(&input.alias)
            }
            CaptureMode::ScopeClock => "@scope_clock".into(),
            CaptureMode::InputChanges => "@*".into(),
            _ => return Ok(expression.into()),
        };
        SamplingExpression::parse(expression)?.sample_values(&trigger)
    }

    pub fn value_bindings(&self) -> impl Iterator<Item = &super::InputDraft> {
        let parsed = SamplingExpression::parse(&self.draft.formula).ok();
        self.bindings.iter().filter(move |input| {
            !parsed
                .as_ref()
                .is_some_and(|p| p.trigger_only(&input.alias))
        })
    }

    #[must_use]
    pub fn sampling(&self, doc: &crate::Document) -> Option<SamplingChoice> {
        match self.sampling_controls(doc).mode {
            CaptureMode::Signal(choice) => Some(choice),
            _ => None,
        }
    }

    pub fn sampling_controls(&self, doc: &crate::Document) -> SamplingControls {
        let (Ok(parsed), Ok(inputs)) = (
            SamplingExpression::parse(&self.draft.formula),
            self.inputs(doc),
        ) else {
            return SamplingControls {
                mode: CaptureMode::Custom,
                scope_clock: None,
            };
        };
        let clock = parsed.clock(doc, &inputs);
        let fully_captured = || {
            super::Program::with_bindings(&self.draft.formula, &inputs)
                .is_ok_and(|program| !program.has_uncaptured_values())
        };
        let mode = match parsed.uniform_trigger() {
            Some(CaptureTrigger::ScopeClock) if fully_captured() => CaptureMode::ScopeClock,
            Some(CaptureTrigger::InputChanges) => CaptureMode::InputChanges,
            Some(CaptureTrigger::Signal(mode, alias)) if fully_captured() => self
                .bindings
                .iter()
                .find(|i| i.alias == *alias && i.slice.trim().is_empty())
                .and_then(|i| SamplingChoice::new(doc, i.source.var()?, *mode).ok())
                .map_or(CaptureMode::Custom, CaptureMode::Signal),
            None if parsed.captures.is_empty() => match clock {
                Ok(Some(_)) => CaptureMode::ScopeClock,
                Ok(None) => CaptureMode::InputChanges,
                Err(_) => CaptureMode::Unresolved,
            },
            _ => CaptureMode::Custom,
        };
        let scope_clock = clock
            .ok()
            .flatten()
            .and_then(|source| doc.clocks.by_source(source))
            .map(|clock| clock.name.clone());
        SamplingControls { mode, scope_clock }
    }
}
