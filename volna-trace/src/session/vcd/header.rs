//! Stream declarations into hierarchy columns, keeping only the open scope stack.

use super::{Scanner, Signals};
use crate::data::hierarchy_columns::ColumnBuilder;
use crate::data::{Direction, Hierarchy, SignalShape, VariableView};
use crate::remote::memory::Reservation;
use anyhow::{Context, Result, bail, ensure};

// Cover growing columns, hierarchy links and the temporary name dictionary.
// Name bytes are reserved separately before copying a token out of the scanner.
fn reserve_row(scratch: &mut Reservation) -> Result<()> {
    scratch.grow(192)?;
    ensure!(
        scratch.bytes() < u64::from(u32::MAX),
        "VCD hierarchy exceeds column limits"
    );
    Ok(())
}

fn name_token(scanner: &mut Scanner<'_, '_>, scratch: &mut Reservation) -> Result<String> {
    let word = std::str::from_utf8(scanner.required()?)?;
    scratch.grow(3 * word.len() as u64)?;
    Ok(word.to_owned())
}

pub(super) fn read(
    scanner: &mut Scanner<'_, '_>,
    signals: &mut Signals,
    scratch: &mut Reservation,
) -> Result<(Hierarchy, i8)> {
    let mut builder = ColumnBuilder::default();
    let mut stack = Vec::new();
    let mut top = None;
    let mut timescale = None;
    loop {
        match scanner.required()? {
            b"$date" | b"$version" | b"$comment" => scanner.skip_comment()?,
            b"$timescale" => {
                ensure!(timescale.is_none(), "duplicate VCD timescale");
                timescale = Some(scale(scanner)?);
            }
            b"$scope" => {
                let kind = name_token(scanner, scratch)?;
                let name = name_token(scanner, scratch)?;
                reserve_row(scratch)?;
                stack.push(builder.push_scope(&name, &kind, "", stack.last().copied(), "", None));
                scanner.end()?;
            }
            b"$upscope" => {
                stack.pop().context("VCD scope underflow")?;
                scanner.end()?;
            }
            b"$var" => {
                let kind = name_token(scanner, scratch)?;
                let width = std::str::from_utf8(scanner.required()?)?.parse::<u32>()?;
                let shape = shape(&kind, width)?;
                let signal = signals.declare(scanner.required()?, shape, scratch)?;
                let mut name = name_token(scanner, scratch)?;
                let index = scanner.required()?;
                if index != b"$end" {
                    ensure!(
                        index.starts_with(b"[") && index.ends_with(b"]"),
                        "invalid VCD index"
                    );
                    scratch.grow(3 * index.len() as u64)?;
                    name.push(' ');
                    name.push_str(std::str::from_utf8(index)?);
                    scanner.end()?;
                }
                reserve_row(scratch)?;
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
                    var_type: &kind,
                    direction: Direction::None,
                    signal,
                    enum_table: None,
                });
            }
            b"$enddefinitions" => {
                scanner.end()?;
                break;
            }
            _ => bail!("unexpected VCD declaration"),
        }
    }
    ensure!(stack.is_empty(), "unclosed VCD scope");
    Ok((builder.finish(), timescale.unwrap_or(-9)))
}

fn shape(kind: &str, width: u32) -> Result<SignalShape> {
    match kind {
        "real" | "realtime" | "shortreal" => Ok(SignalShape::Real),
        "string" => Ok(SignalShape::Text),
        "event" if width == 1 => Ok(SignalShape::Event),
        "integer" | "parameter" | "reg" | "supply0" | "supply1" | "time" | "tri" | "triand"
        | "trior" | "trireg" | "tri0" | "tri1" | "wand" | "wire" | "wor" | "bit" | "logic"
        | "int" | "shortint" | "longint" | "byte" | "enum" => match width {
            0 => bail!("zero VCD width"),
            1 => Ok(SignalShape::Bit),
            _ => Ok(SignalShape::Vector { width }),
        },
        _ => bail!("unsupported VCD variable type or width"),
    }
}

fn scale(scanner: &mut Scanner<'_, '_>) -> Result<i8> {
    let word = scanner.required()?;
    let (factor, unit) = word.split_at(word.iter().take_while(|c| c.is_ascii_digit()).count());
    let exponent = match factor {
        b"1" => 0,
        b"10" => 1,
        b"100" => 2,
        _ => bail!("invalid VCD timescale multiplier"),
    };
    let unit = if unit.is_empty() {
        scanner.required()?
    } else {
        unit
    };
    let base = match unit {
        b"s" => 0,
        b"ms" => -3,
        b"us" => -6,
        b"ns" => -9,
        b"ps" => -12,
        b"fs" => -15,
        _ => bail!("invalid VCD timescale unit"),
    };
    scanner.end()?;
    Ok(base + exponent)
}
