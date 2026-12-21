//! VCD is interleaved by time. Build complete histories once, then release the source.

mod header;
mod scanner;

use super::foreign::Progress;
use super::history::History;
use super::{Hierarchy, MemoryBudget, Session, SignalHistory, SignalLoads, SignalRef, TraceInfo};
use crate::data::SignalShape;
use crate::data::value_view::ValueView;
use crate::remote::memory::Reservation;
use anyhow::{Context, Result, bail, ensure};
use scanner::Scanner;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

struct VcdSession {
    info: TraceInfo,
    hierarchy: Hierarchy,
    histories: Vec<Arc<History<4>>>,
    storage: Reservation,
    resident: u64,
}

impl Session for VcdSession {
    fn resident_bytes(&self) -> u64 {
        self.resident
    }
    fn memory_budget(&self) -> Option<MemoryBudget> {
        Some(self.storage.budget())
    }
    fn format(&self) -> Option<&'static str> {
        Some("VCD")
    }
    fn info(&self) -> &TraceInfo {
        &self.info
    }
    fn hierarchy(&self) -> &Hierarchy {
        &self.hierarchy
    }
    fn load_signals(&self, signals: &[SignalRef]) -> SignalLoads {
        signals
            .iter()
            .map(|&id| (id, self.load_signal(id)))
            .collect()
    }
    fn load_signal(&self, signal: SignalRef) -> Result<Arc<dyn SignalHistory>> {
        Ok(self
            .histories
            .get(signal.0 as usize)
            .with_context(|| format!("unknown VCD signal {}", signal.0))?
            .clone())
    }
}

pub(super) fn open(
    name: String,
    input: &mut dyn Read,
    budget: &MemoryBudget,
    progress: &mut Progress<'_>,
) -> Result<Arc<dyn Session>> {
    let mut scanner = Scanner::new(input, progress, budget.reserve(0)?);
    read(name, &mut scanner, budget)
        .map_err(|e| anyhow::anyhow!("VCD byte {}: {e:#}", scanner.position()))
}

fn read(
    name: String,
    scanner: &mut Scanner<'_, '_>,
    budget: &MemoryBudget,
) -> Result<Arc<dyn Session>> {
    let mut scratch = budget.reserve(0)?;
    let mut signals = Signals::default();
    let (hierarchy, timescale) = header::read(scanner, &mut signals, &mut scratch)?;
    let (end, count) = signals.changes(scanner)?;
    let info = TraceInfo {
        name,
        design_id: None,
        time_unit: None,
        timescale,
        time_range: (0, end),
        signal_count: signals.histories.len(),
        change_count: Some(count),
    };
    let mut histories = Vec::with_capacity(info.signal_count);
    for (i, history) in signals.histories.into_iter().enumerate() {
        if i.is_multiple_of(4096) {
            scanner.checkpoint()?;
        }
        histories.push(Arc::new(history.finish()?));
    }
    drop((signals.dense, signals.sparse));
    drop(scratch);
    let storage = budget.reserve(
        hierarchy.resident_bytes() + (histories.capacity() * size_of::<Arc<History<4>>>()) as u64,
    )?;
    let resident = storage.bytes() + histories.iter().map(|h| h.resident_bytes()).sum::<u64>();
    Ok(Arc::new(VcdSession {
        info,
        hierarchy,
        histories,
        storage,
        resident,
    }))
}

#[derive(Default)]
struct Signals {
    dense: Vec<Option<SignalRef>>,
    sparse: HashMap<Vec<u8>, SignalRef>,
    histories: Vec<History<4>>,
}

// Producers usually count in printable base 94, least significant digit first.
// A long or out-of-order code must never determine an allocation size.
fn ordinal(code: &[u8]) -> Option<usize> {
    if code.is_empty() || code.len() > 4 {
        return None;
    }
    let mut id = 0usize;
    for &digit in code.iter().rev() {
        if !digit.is_ascii_graphic() {
            return None;
        }
        id = id * 94 + usize::from(digit - b' ');
    }
    Some(id - 1)
}

impl Signals {
    fn lookup(&self, code: &[u8]) -> Option<SignalRef> {
        ordinal(code)
            .and_then(|i| self.dense.get(i).copied().flatten())
            .or_else(|| self.sparse.get(code).copied())
    }

    fn declare(
        &mut self,
        code: &[u8],
        shape: SignalShape,
        scratch: &mut Reservation,
    ) -> Result<SignalRef> {
        ensure!(
            code.iter().all(u8::is_ascii_graphic),
            "invalid VCD identifier"
        );
        if let Some(id) = self.lookup(code) {
            ensure!(
                self.histories[id.0 as usize].shape() == shape,
                "incompatible VCD alias"
            );
            return Ok(id);
        }
        let id = SignalRef(u32::try_from(self.histories.len())?);
        // Allow room for Vec growth, the identifier lookup and the final Arc table.
        scratch.grow(192 + code.len() as u64)?;
        if let Some(index) = ordinal(code).filter(|&i| i <= self.histories.len() * 2 + 32) {
            if index >= self.dense.len() {
                self.dense.resize(index + 1, None);
            }
            self.dense[index] = Some(id);
        } else {
            self.sparse.insert(code.to_vec(), id);
        }
        self.histories.push(History::new(shape, &scratch.budget())?);
        Ok(id)
    }

    fn history(&mut self, code: &[u8]) -> Result<&mut History<4>> {
        let id = self.lookup(code).context("undeclared VCD identifier")?;
        Ok(&mut self.histories[id.0 as usize])
    }

    fn blackout(&mut self, time: u64, scanner: &mut Scanner<'_, '_>) -> Result<()> {
        // Some writers omit unchanged or all X assignments from $dumpoff.
        for (i, h) in self.histories.iter_mut().enumerate() {
            if i.is_multiple_of(4096) {
                scanner.checkpoint()?;
            }
            if h.shape().is_digital()
                && let Some(last) = h.len().checked_sub(1)
                && let ValueView::Logic(bits) = h.value_view(Some(last))
                && (0..bits.width).any(|bit| bits.bit(bit) != b'x')
            {
                h.binary(time, b"x")?;
            }
        }
        Ok(())
    }

    fn changes(&mut self, scanner: &mut Scanner<'_, '_>) -> Result<(u64, u64)> {
        let mut time = 0;
        let mut count = 0;
        enum Dump {
            Values,
            Off,
        }
        let mut dump = None;
        while let Some((word, id)) = scanner.change()? {
            let value = &word[1..];
            match word[0] {
                b'#' => {
                    ensure!(dump.is_none(), "timestamp inside a VCD dump command");
                    let next = std::str::from_utf8(value)?.parse()?;
                    ensure!(time <= next, "decreasing VCD timestamp");
                    time = next;
                    continue;
                }
                b'$' => {
                    match word {
                        b"$comment" => scanner.skip_comment()?,
                        b"$dumpvars" | b"$dumpall" | b"$dumpon" | b"$dumpoff" => {
                            ensure!(dump.is_none(), "nested VCD dump command");
                            dump = Some(if word == b"$dumpoff" {
                                Dump::Off
                            } else {
                                Dump::Values
                            });
                        }
                        b"$end" => {
                            if let Dump::Off = dump.take().context("unmatched $end")? {
                                self.blackout(time, scanner)?;
                            }
                        }
                        _ => bail!("unexpected VCD directive"),
                    }
                    continue;
                }
                b'0' | b'1' | b'x' | b'X' | b'z' | b'Z' => {
                    let h = self.history(value)?;
                    ensure!(
                        matches!(h.shape(), SignalShape::Bit | SignalShape::Event),
                        "scalar on non-scalar signal"
                    );
                    h.binary(time, &word[..1])?;
                }
                b'b' | b'B' => self.history(id)?.binary(time, value)?,
                b'r' | b'R' => self
                    .history(id)?
                    .real(time, std::str::from_utf8(value)?.parse()?)?,
                b's' | b'S' => self.history(id)?.text(time, value)?,
                _ => bail!("invalid VCD change"),
            }
            count += 1;
        }
        ensure!(dump.is_none(), "unterminated VCD dump command");
        Ok((time, count))
    }
}
