//! Complete histories with fixed-stride logic and real samples.

use anyhow::{Context, Result, ensure};
use fst_reader::FstSignalValue;

use crate::data::value_view::{LogicView, ValueView};
use crate::data::{Bit, SignalHistory, SignalShape, WaveValue};
use crate::remote::memory::{MemoryBudget, Reservation};

pub(super) struct History {
    shape: SignalShape,
    times: Vec<u64>,
    data: Vec<u8>,
    ends: Vec<usize>,
    storage: Reservation,
}

fn reserve<T>(vec: &mut Vec<T>, n: usize, storage: &mut Reservation) -> Result<()> {
    let end = vec
        .len()
        .checked_add(n)
        .context("FST history length overflow")?;
    if end > vec.capacity() {
        let target = end.max(4).max(vec.capacity().saturating_mul(2));
        let extra = (target - vec.capacity())
            .checked_mul(size_of::<T>())
            .context("FST history size overflow")?;
        storage.grow_object("FST history", extra as u64)?;
        vec.try_reserve_exact(target - vec.len())?;
    }
    Ok(())
}

impl History {
    pub fn new(shape: SignalShape, budget: &MemoryBudget) -> Result<Self> {
        Ok(Self {
            shape,
            times: Vec::new(),
            data: Vec::new(),
            ends: Vec::new(),
            storage: budget.reserve_object("FST history", size_of::<Self>() as u64)?,
        })
    }

    pub fn push(&mut self, time: u64, value: FstSignalValue<'_>) -> Result<()> {
        ensure!(
            self.times.last().is_none_or(|&prev| prev <= time),
            "unordered FST changes"
        );
        reserve(&mut self.times, 1, &mut self.storage)?;
        match (self.shape, value) {
            (SignalShape::Real, FstSignalValue::Real(v)) => {
                reserve(&mut self.data, 8, &mut self.storage)?;
                self.data.extend_from_slice(&v.to_ne_bytes());
            }
            (SignalShape::Text, FstSignalValue::String(bytes)) => {
                reserve(&mut self.data, bytes.len(), &mut self.storage)?;
                reserve(&mut self.ends, 1, &mut self.storage)?;
                self.data.extend_from_slice(bytes);
                self.ends.push(self.data.len());
            }
            (
                SignalShape::Bit | SignalShape::Event | SignalShape::Vector { .. },
                FstSignalValue::String(bytes),
            ) => {
                ensure!(
                    bytes.len() == self.shape.width().max(1) as usize,
                    "FST logic width differs from declaration"
                );
                let len = bytes.len().div_ceil(2);
                reserve(&mut self.data, len, &mut self.storage)?;
                for pair in bytes.chunks(2) {
                    let lo = code(pair[0])?;
                    let hi = if pair.len() == 2 { code(pair[1])? } else { 0 };
                    self.data.push(lo | hi << 4);
                }
            }
            _ => anyhow::bail!("FST value differs from declaration"),
        }
        self.times.push(time);
        Ok(())
    }
}

fn code(byte: u8) -> Result<u8> {
    let code = vtr::signal::code_from_ascii(byte);
    ensure!(
        vtr::signal::CODE_ASCII[code as usize] == byte.to_ascii_lowercase(),
        "unsupported FST logic state"
    );
    Ok(code)
}

impl SignalHistory for History {
    fn resident_bytes(&self) -> u64 {
        self.storage.bytes()
    }
    fn shape(&self) -> SignalShape {
        self.shape
    }
    fn len(&self) -> usize {
        self.times.len()
    }
    fn index_at(&self, time: u64) -> Option<usize> {
        self.times.partition_point(|&t| t <= time).checked_sub(1)
    }
    fn time(&self, index: usize) -> u64 {
        self.times[index]
    }
    fn value_view(&self, index: Option<usize>) -> ValueView<'_> {
        let Some(i) = index else {
            return ValueView::Unavailable;
        };
        match self.shape {
            SignalShape::Real => ValueView::Real(f64::from_ne_bytes(
                self.data[i * 8..i * 8 + 8].try_into().unwrap(),
            )),
            SignalShape::Text => {
                let start = if i == 0 { 0 } else { self.ends[i - 1] };
                ValueView::Bytes((&self.data[start..self.ends[i]]).into())
            }
            shape => {
                let width = shape.width().max(1) as usize;
                let stride = width.div_ceil(2);
                ValueView::Logic(LogicView::nibbles_msb(
                    width,
                    &self.data[i * stride..(i + 1) * stride],
                ))
            }
        }
    }
    fn value(&self, index: Option<usize>) -> WaveValue {
        match self.value_view(index) {
            ValueView::Unavailable => WaveValue::Unavailable,
            ValueView::Bytes(bytes) => WaveValue::Bytes(bytes.into_owned()),
            ValueView::Text(s) => WaveValue::Text(s.into_owned()),
            ValueView::Real(v) => WaveValue::Real(v),
            ValueView::Logic(v) => {
                WaveValue::Bits((0..v.width).map(|i| char::from(v.bit(i))).collect())
            }
        }
    }
    fn bit(&self, index: Option<usize>) -> Bit {
        match self.value_view(index) {
            ValueView::Logic(v) => Bit::from_ascii(v.bit(0)),
            ValueView::Unavailable => Bit::Unavailable,
            _ => Bit::Other,
        }
    }
}
