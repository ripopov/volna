//! FST metadata stays with the decoder. Only requested histories leave the loading worker.

mod sections;

use anyhow::{Context, Result, ensure};
use fst_reader::{
    FstFilter, FstHierarchyEntry as Entry, FstReader, FstSignalHandle, FstSignalValue, FstVarType,
    ReadSignalsError,
};
use std::sync::{Arc, Mutex};

use super::foreign::{Input, Progress};
use super::history::History;
use super::{Hierarchy, MemoryBudget, Session, SignalHistory, SignalLoads, SignalRef, TraceInfo};
use crate::data::hierarchy_columns::ColumnBuilder;
use crate::data::source::EnumTable;
use crate::data::{SignalShape, VariableView};
use crate::remote::memory::Reservation;

type Reader = FstReader<Box<dyn Input>>;

struct FstSession {
    reader: Mutex<Reader>,
    hierarchy: Hierarchy,
    shapes: Vec<SignalShape>,
    info: TraceInfo,
    storage: Reservation,
    scratch: u64,
}

// fst-reader 0.17 uses assertions for some corrupt compressed streams.
// Discard the partial result and never reuse a decoder that unwound.
fn decode<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .map_err(|_| anyhow::anyhow!("malformed FST data"))?
}

pub(super) fn open(
    name: String,
    mut input: Box<dyn Input>,
    mut storage: Reservation,
    progress: &mut Progress<'_>,
) -> Result<Arc<dyn Session>> {
    let layout = sections::inspect(&mut *input, progress)?;
    storage.grow(layout.resident)?;
    let mut scratch = storage.budget().reserve(layout.opening)?;
    let (reader, hierarchy, shapes) = decode(|| {
        let mut reader = FstReader::open(input).context("open FST metadata")?;
        let (hierarchy, shapes) = hierarchy(&mut reader, layout.handles, &mut scratch, progress)?;
        Ok((reader, hierarchy, shapes))
    })?;
    let bytes = hierarchy.resident_bytes();
    drop(scratch);
    storage.grow(bytes)?;
    let header = reader.get_header();
    let info = TraceInfo {
        name,
        design_id: None,
        time_unit: None,
        timescale: header.timescale_exponent,
        time_range: (header.start_time, header.end_time),
        signal_count: shapes.len(),
        change_count: None,
    };
    Ok(Arc::new(FstSession {
        reader: Mutex::new(reader),
        hierarchy,
        shapes,
        info,
        storage,
        scratch: layout.loading,
    }))
}

fn hierarchy(
    reader: &mut Reader,
    handles: usize,
    scratch: &mut Reservation,
    progress: &mut Progress<'_>,
) -> Result<(Hierarchy, Vec<SignalShape>)> {
    let mut builder = ColumnBuilder::default();
    let mut stack = Vec::new();
    let mut top = None;
    let mut shapes = Vec::with_capacity(handles);
    let mut tables = Vec::new();
    let mut enum_ids = std::collections::HashSet::new();
    let mut pending = None;
    // Reserve room for column growth, links and the transient name dictionary
    // during construction. Only the finished columns remain charged after open.
    let mut vars = 0u64;
    let total = reader.get_header().var_count;
    let mut append = |entry: Entry| -> Result<()> {
        match entry {
            Entry::Scope {
                tpe,
                name,
                component,
            } => {
                scratch.grow(192 + (name.len() + component.len()) as u64)?;
                let kind = vtr::ScopeType::from_code(tpe as u16).name();
                stack.push(builder.push_scope(
                    &name,
                    kind,
                    &component,
                    stack.last().copied(),
                    "",
                    None,
                ));
            }
            Entry::UpScope => {
                stack.pop().context("FST scope underflow")?;
            }
            Entry::EnumTable {
                handle,
                mut mapping,
                ..
            } => {
                let id = u32::try_from(handle)?;
                ensure!(enum_ids.insert(id), "duplicate FST enum table");
                for pair in &mut mapping {
                    std::mem::swap(&mut pair.0, &mut pair.1);
                }
                let table = EnumTable {
                    id,
                    entries: mapping,
                };
                scratch.grow(table.resident_bytes())?;
                tables.push(table);
                pending = Some(id);
            }
            Entry::EnumTableRef { handle } => {
                let id = u32::try_from(handle)?;
                ensure!(enum_ids.contains(&id), "unknown FST enum table");
                pending = Some(id);
            }
            Entry::Var {
                tpe,
                direction,
                name,
                length,
                handle,
                ..
            } => {
                if vars.is_multiple_of(1024) {
                    progress(vars, Some(total))?;
                }
                vars += 1;
                ensure!(vars <= total, "excess FST variables");
                scratch.grow(128 + name.len() as u64)?;
                let shape = match tpe {
                    FstVarType::Event => SignalShape::Event,
                    FstVarType::GenericString | FstVarType::Port => SignalShape::Text,
                    t if t.is_real() => SignalShape::Real,
                    _ if length <= 1 => SignalShape::Bit,
                    _ => SignalShape::Vector { width: length },
                };
                let index = handle.get_index();
                if index == shapes.len() && index < handles {
                    shapes.push(shape);
                } else {
                    ensure!(
                        shapes.get(index) == Some(&shape),
                        "invalid or incompatible FST alias"
                    );
                }
                let scope = stack.last().copied().unwrap_or_else(|| {
                    *top.get_or_insert_with(|| {
                        builder.push_scope("(top)", "module", "", None, "", None)
                    })
                });
                builder.push_var(VariableView {
                    description: "",
                    name: &name,
                    scope,
                    shape,
                    var_type: vtr::VarType::from_code(tpe as u16).name(),
                    direction: vtr::Direction::from_u8(direction as u8).into(),
                    signal: SignalRef(index as u32),
                    enum_table: pending.take(),
                });
            }
            _ => {}
        }
        Ok(())
    };
    let mut result = Ok(());
    reader
        .read_hierarchy(|entry| {
            if result.is_ok() {
                result = append(entry);
            }
        })
        .context("read FST hierarchy")?;
    result?;
    ensure!(
        stack.is_empty() && shapes.len() == handles && vars == total,
        "incomplete FST hierarchy"
    );
    progress(vars, Some(total))?;
    let mut hierarchy = builder.finish();
    hierarchy.enum_tables = Arc::new(tables);
    Ok((hierarchy, shapes))
}

impl FstSession {
    fn batch(&self, signals: &[SignalRef]) -> Result<SignalLoads> {
        let budget = self.storage.budget();
        // Reuse the decoder filter as the index. A sparse request should never
        // need a second table sized to the entire design.
        let _selection = budget.reserve(std::mem::size_of_val(signals) as u64)?;
        let mut handles = Vec::with_capacity(signals.len());
        for &SignalRef(id) in signals {
            if (id as usize) < self.shapes.len() {
                handles.push(FstSignalHandle::from_index(id as usize));
            }
        }
        handles.sort_unstable_by_key(FstSignalHandle::get_index);
        handles.dedup();
        let filter = FstFilter::filter_signals(handles);
        let selected = filter.include.as_deref().context("missing FST selection")?;
        let slot = |id: usize| {
            let offset = id.checked_sub(selected.first()?.get_index())?;
            if selected.get(offset).is_some_and(|h| h.get_index() == id) {
                Some(offset)
            } else {
                selected
                    .binary_search_by_key(&id, FstSignalHandle::get_index)
                    .ok()
            }
        };
        let mut histories = selected
            .iter()
            .map(|h| History::<9>::new(self.shapes[h.get_index()], &budget))
            .collect::<Result<Vec<_>>>()?;
        if !selected.is_empty() {
            decode(|| {
                let mut reader = self
                    .reader
                    .lock()
                    .map_err(|_| anyhow::anyhow!("FST decoder failed, reopen recording"))?;
                let _scratch = budget.reserve(self.scratch)?;
                reader
                    .read_signals(&filter, |time, handle, value| {
                        ensure!(
                            (self.info.time_range.0..=self.info.time_range.1).contains(&time),
                            "FST change outside recording range"
                        );
                        let index = slot(handle.get_index()).context("unexpected FST signal")?;
                        let history = &mut histories[index];
                        match value {
                            FstSignalValue::Real(v) => history.real(time, v),
                            FstSignalValue::String(bytes)
                                if history.shape() == SignalShape::Text =>
                            {
                                history.text(time, bytes)
                            }
                            FstSignalValue::String(bytes) => history.logic(time, bytes),
                        }
                    })
                    .map_err(|e| match e {
                        ReadSignalsError::CallbackError(err) => err,
                        ReadSignalsError::ReadError(err) => {
                            anyhow::Error::from(err).context("read FST changes")
                        }
                    })
            })?;
        }
        let histories: Vec<_> = histories
            .into_iter()
            .map(|h| Arc::new(h) as Arc<dyn SignalHistory>)
            .collect();
        Ok(signals
            .iter()
            .map(|&id| {
                let history = slot(id.0 as usize)
                    .map(|index| histories[index].clone())
                    .with_context(|| format!("unknown FST signal {}", id.0));
                (id, history)
            })
            .collect())
    }
}

impl Session for FstSession {
    fn resident_bytes(&self) -> u64 {
        self.storage.bytes()
    }
    fn memory_budget(&self) -> Option<MemoryBudget> {
        Some(self.storage.budget())
    }
    fn format(&self) -> Option<&'static str> {
        Some("FST")
    }
    fn info(&self) -> &TraceInfo {
        &self.info
    }
    fn hierarchy(&self) -> &Hierarchy {
        &self.hierarchy
    }
    fn load_signal(&self, signal: SignalRef) -> Result<Arc<dyn SignalHistory>> {
        self.load_signals(&[signal]).pop().unwrap().1
    }
    fn load_signals(&self, signals: &[SignalRef]) -> SignalLoads {
        if signals.is_empty() {
            return Vec::new();
        }
        self.batch(signals).unwrap_or_else(|error| {
            signals
                .iter()
                .map(|&id| {
                    let error = if id.0 as usize >= self.shapes.len() {
                        anyhow::anyhow!("unknown FST signal {}", id.0)
                    } else {
                        anyhow::anyhow!("{error:#}")
                    };
                    (id, Err(error))
                })
                .collect()
        })
    }
}
