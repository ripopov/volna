//! Clock readouts and their numeric values at the same precision.

use super::{ClockTimeline, CycleAt};
use std::fmt;

#[derive(Clone, Copy)]
pub(crate) enum CycleReadout {
    Position(i64, CycleAt),
    Duration(i128),
}

impl CycleReadout {
    pub fn elapsed(clock: &ClockTimeline, begin: u64, end: u64) -> Option<Self> {
        let first = clock.cycle_at(begin)?;
        let last = clock.cycle_at(end)?;
        if first.stopped || last.stopped || end < begin {
            return None;
        }
        // Subtract whole cycles before rounding so late timestamps retain short durations.
        let whole = i128::from(last.cycle) - i128::from(first.cycle);
        let fraction = last.fraction - first.fraction;
        Some(Self::Duration(whole * 100 + hundredths(fraction)))
    }

    pub fn hundredths(self) -> i128 {
        match self {
            Self::Duration(value) => value,
            Self::Position(cycle, at) => {
                i128::from(cycle) * 100
                    + if at.stopped {
                        0
                    } else {
                        hundredths(at.fraction)
                    }
            }
        }
    }

    pub fn decimal(self) -> DecimalCycles {
        DecimalCycles(self.hundredths())
    }
}

fn hundredths(fraction: f64) -> i128 {
    (fraction * 100.0).round_ties_even() as i128
}

pub(crate) struct DecimalCycles(i128);

impl fmt::Display for DecimalCycles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0 / 100)?;
        if self.0 % 100 != 0 {
            write!(f, ".{:02}", self.0 % 100)?;
        }
        Ok(())
    }
}

impl fmt::Display for CycleReadout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Position(cycle, at) if at.stopped => write!(f, "{cycle} (stopped)"),
            Self::Position(cycle, at) if at.fraction > 0.0 => {
                let fraction = hundredths(at.fraction);
                write!(f, "{cycle} + {}.{:02}", fraction / 100, fraction % 100)
            }
            Self::Position(cycle, _) => cycle.fmt(f),
            Self::Duration(_) => self.decimal().fmt(f),
        }
    }
}
