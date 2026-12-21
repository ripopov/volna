//! Complete histories with fixed-stride logic and real samples.

use anyhow::{Context, Result, ensure};

use crate::data::value_view::{LogicView, ValueView};
use crate::data::{Bit, SignalHistory, SignalShape, WaveValue};
use crate::remote::memory::{MemoryBudget, Reservation};

pub(super) struct History<const STATES: u8> {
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
        .context("signal history length overflow")?;
    if end > vec.capacity() {
        let target = end.max(4).max(vec.capacity().saturating_mul(2));
        let extra = (target - vec.capacity())
            .checked_mul(size_of::<T>())
            .context("signal history size overflow")?;
        storage.grow_object("signal history", extra as u64)?;
        vec.try_reserve_exact(target - vec.len())?;
    }
    Ok(())
}

impl<const STATES: u8> History<STATES> {
    pub fn new(shape: SignalShape, budget: &MemoryBudget) -> Result<Self> {
        Ok(Self {
            shape,
            times: Vec::new(),
            data: Vec::new(),
            ends: Vec::new(),
            storage: budget.reserve_object("signal history", size_of::<Self>() as u64)?,
        })
    }

    fn append(&mut self, time: u64, len: usize) -> Result<&mut [u8]> {
        ensure!(
            self.times.last().is_none_or(|&prev| prev <= time),
            "unordered signal changes"
        );
        reserve(&mut self.times, 1, &mut self.storage)?;
        reserve(&mut self.data, len, &mut self.storage)?;
        self.times.push(time);
        let start = self.data.len();
        self.data.resize(start + len, 0);
        Ok(&mut self.data[start..])
    }

    pub fn real(&mut self, time: u64, value: f64) -> Result<()> {
        ensure!(
            self.shape == SignalShape::Real,
            "real value on non-real signal"
        );
        self.append(time, 8)?.copy_from_slice(&value.to_ne_bytes());
        Ok(())
    }

    pub fn text(&mut self, time: u64, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.shape == SignalShape::Text,
            "string value on non-string signal"
        );
        reserve(&mut self.ends, 1, &mut self.storage)?;
        self.append(time, bytes.len())?.copy_from_slice(bytes);
        self.ends.push(self.data.len());
        Ok(())
    }
}

impl History<4> {
    // An initial X is a value before the first transition, not a change at time zero.
    pub fn finish(mut self) -> Result<Self> {
        if self.shape.is_digital() && self.times.first() != Some(&0) {
            let len = (self.shape.width() as usize).div_ceil(4);
            reserve(&mut self.data, len, &mut self.storage)?;
            self.data.resize(self.data.len() + len, 0xaa);
        }
        Ok(self)
    }

    pub fn binary(&mut self, time: u64, bits: &[u8]) -> Result<()> {
        ensure!(
            self.shape.is_digital() || self.shape == SignalShape::Event,
            "logic value on non-logic signal"
        );
        let width = self.shape.width().max(1) as usize;
        ensure!(
            !bits.is_empty() && bits.len() <= width,
            "invalid VCD vector width"
        );
        let dst = self.append(time, width.div_ceil(4))?;
        for (byte, chunk) in dst.iter_mut().zip(bits.rchunks(4)) {
            for &bit in chunk {
                *byte = (*byte << 2)
                    | match bit {
                        b'0' => 0,
                        b'1' => 1,
                        b'x' | b'X' => 2,
                        b'z' | b'Z' => 3,
                        _ => anyhow::bail!("invalid VCD logic state"),
                    };
            }
        }
        if bits.len() < width {
            let pad = match bits[0] {
                b'x' | b'X' => 0xaa,
                b'z' | b'Z' => 0xff,
                _ => 0,
            };
            dst[bits.len() / 4] |= pad << (2 * (bits.len() % 4));
            dst[bits.len() / 4 + 1..].fill(pad);
        }
        Ok(())
    }
}

impl History<9> {
    pub fn logic(&mut self, time: u64, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.shape.is_digital() || self.shape == SignalShape::Event,
            "logic value on non-logic signal"
        );
        ensure!(
            bytes.len() == self.shape.width().max(1) as usize,
            "FST logic width differs from declaration"
        );
        let dst = self.append(time, bytes.len().div_ceil(2))?;
        for (byte, pair) in dst.iter_mut().zip(bytes.chunks(2)) {
            let lo = code(pair[0])?;
            let hi = if pair.len() == 2 { code(pair[1])? } else { 0 };
            *byte = lo | hi << 4;
        }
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

impl<const STATES: u8> SignalHistory for History<STATES> {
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
            if STATES == 4 && self.shape.is_digital() && self.times.first() != Some(&0) {
                let width = self.shape.width();
                let start = self.times.len() * (width as usize).div_ceil(4);
                return ValueView::Logic(LogicView::packed_lsb(
                    u64::from(width),
                    4,
                    &self.data[start..],
                ));
            }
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
                if STATES == 4 {
                    let stride = width.div_ceil(4);
                    return ValueView::Logic(LogicView::packed_lsb(
                        width as u64,
                        4,
                        &self.data[i * stride..(i + 1) * stride],
                    ));
                }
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
