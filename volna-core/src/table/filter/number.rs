//! Decimal comparisons keep integer and fixed-point trace values exact.

use crate::data::text::Radix;
use crate::trace::Unit;
use anyhow::{Result, ensure};
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug)]
pub(super) struct Number {
    coefficient: i128,
    exponent: i64,
}

#[derive(Clone, Copy)]
enum TimeUnit {
    Ticks,
    Seconds(i64),
}

fn split_unit(input: &str) -> (&str, Option<TimeUnit>) {
    use TimeUnit::{Seconds, Ticks};
    let input = input.trim();
    for (suffix, unit) in [
        ("ticks", Ticks),
        ("tick", Ticks),
        ("fs", Seconds(-15)),
        ("ps", Seconds(-12)),
        ("ns", Seconds(-9)),
        ("us", Seconds(-6)),
        ("µs", Seconds(-6)),
        ("ms", Seconds(-3)),
        ("s", Seconds(0)),
    ] {
        if let Some(number) = input.strip_suffix(suffix) {
            return (number.trim_end(), Some(unit));
        }
    }
    (input, None)
}

impl Number {
    pub fn new(coefficient: i128, exponent: i64) -> Self {
        Self {
            coefficient,
            exponent,
        }
    }

    fn parse(
        number: &str,
        suffix: Option<TimeUnit>,
        unit: Option<&Unit>,
        radix: Radix,
    ) -> Result<Self> {
        ensure!(!number.is_empty(), "Enter a number after the operator");
        let mut exponent = 0i64;
        if let Some(suffix) = suffix {
            let base = unit.ok_or_else(|| anyhow::anyhow!("Time units require a time column"))?;
            if let TimeUnit::Seconds(scale) = suffix {
                ensure!(
                    base.name.is_none(),
                    "Recording uses named time units; use raw ticks"
                );
                exponent = scale - i64::from(base.timescale);
            }
        }
        let negative = number.starts_with('-');
        let unsigned = number.strip_prefix(['-', '+']).unwrap_or(number);
        let (digits, radix) = match unsigned.as_bytes() {
            [b'0', b'x' | b'X', ..] => (&unsigned[2..], Radix::Hex),
            [b'0', b'b' | b'B', ..] => (&unsigned[2..], Radix::Bin),
            [b'0', b'd' | b'D', ..] => (&unsigned[2..], Radix::Dec),
            _ => (unsigned, radix),
        };
        ensure!(
            !digits.starts_with(['-', '+']),
            "Place one sign before the number"
        );
        let sign = if negative { "-" } else { "" };
        if radix != Radix::Dec {
            let base = if radix == Radix::Hex { 16 } else { 2 };
            let value = i128::from_str_radix(&format!("{sign}{digits}"), base).map_err(|_| {
                anyhow::anyhow!("Invalid {} number. Use 0d for decimal.", radix.name())
            })?;
            return Ok(Self::new(value, exponent));
        }
        let number = digits;
        let (number, power) = number
            .split_once(['e', 'E'])
            .map_or(Ok((number, 0)), |(n, p)| {
                Ok::<_, anyhow::Error>((n, p.parse::<i64>()?))
            })?;
        exponent = exponent
            .checked_add(power)
            .ok_or_else(|| anyhow::anyhow!("Exponent is too large"))?;
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        ensure!(
            fraction.bytes().all(|b| b.is_ascii_digit()),
            "Invalid decimal fraction"
        );
        let coefficient = format!("{sign}{whole}{fraction}").parse::<i128>()?;
        exponent = exponent
            .checked_sub(i64::try_from(fraction.len())?)
            .ok_or_else(|| anyhow::anyhow!("Exponent is too small"))?;
        Ok(Self::new(coefficient, exponent))
    }

    fn compare(self, other: Self) -> Ordering {
        if self.exponent == other.exponent {
            return self.coefficient.cmp(&other.coefficient);
        }
        let sign = self.coefficient.signum().cmp(&other.coefficient.signum());
        if sign != Ordering::Equal || self.coefficient == 0 {
            return sign;
        }
        let (mut a, mut b) = (
            self.coefficient.unsigned_abs(),
            other.coefficient.unsigned_abs(),
        );
        let (da, db) = (a.ilog10(), b.ilog10());
        let magnitude = (i128::from(self.exponent) + i128::from(da))
            .cmp(&(i128::from(other.exponent) + i128::from(db)));
        let order = if magnitude == Ordering::Equal {
            let (mut pa, mut pb) = (10u128.pow(da), 10u128.pow(db));
            loop {
                let order = (a / pa).cmp(&(b / pb));
                if order != Ordering::Equal || (pa == 1 && pb == 1) {
                    break order;
                }
                a %= pa;
                b %= pb;
                if pa > 1 {
                    pa /= 10;
                } else {
                    a *= 10;
                }
                if pb > 1 {
                    pb /= 10;
                } else {
                    b *= 10;
                }
            }
        } else {
            magnitude
        };
        if self.coefficient < 0 {
            order.reverse()
        } else {
            order
        }
    }

    fn real(self) -> f64 {
        // A separate power and multiplication can round twice, even for 0.3.
        format!("{}e{}", self.coefficient, self.exponent)
            .parse()
            .expect("integer coefficient and decimal exponent")
    }
}

#[derive(Clone, Copy)]
enum Operator {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl Operator {
    fn matches(self, ordering: Ordering) -> bool {
        match self {
            Self::Eq => ordering == Ordering::Equal,
            Self::Ne => ordering != Ordering::Equal,
            Self::Lt => ordering == Ordering::Less,
            Self::Le => ordering != Ordering::Greater,
            Self::Gt => ordering == Ordering::Greater,
            Self::Ge => ordering != Ordering::Less,
        }
    }
}

struct Term {
    operator: Operator,
    number: Number,
    real: f64,
    ticks: bool,
}
impl Term {
    fn new(operator: Operator, number: Number, ticks: bool) -> Self {
        Self {
            operator,
            number,
            real: number.real(),
            ticks,
        }
    }
}

pub(super) struct Expression(Vec<Vec<Term>>);
impl Expression {
    #[cfg(test)]
    fn compile(input: &str, unit: Option<&Unit>) -> Result<Self> {
        Self::compile_radix(input, unit, Radix::Dec)
    }

    pub fn compile_radix(input: &str, unit: Option<&Unit>, radix: Radix) -> Result<Self> {
        use std::sync::LazyLock;
        static OR: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"(?i)\s+OR\s+|\|\|").unwrap());
        static AND: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"(?i)\s+AND\s+|&&").unwrap());
        let mut groups = Vec::new();
        for group in OR.split(input) {
            let mut terms = Vec::new();
            for term in AND.split(group) {
                let term = term.trim();
                if let Some((low, high)) = term.split_once("..") {
                    let (low, low_unit) = split_unit(low);
                    let (high, high_unit) = split_unit(high);
                    let ticks = low_unit.is_some() || high_unit.is_some();
                    let low = Number::parse(low, low_unit.or(high_unit), unit, radix)?;
                    let high = Number::parse(high, high_unit.or(low_unit), unit, radix)?;
                    ensure!(
                        low.compare(high) != Ordering::Greater,
                        "Range start exceeds its end"
                    );
                    terms.extend([
                        Term::new(Operator::Ge, low, ticks),
                        Term::new(Operator::Le, high, ticks),
                    ]);
                    continue;
                }
                let (operator, value) = [
                    (">=", Operator::Ge),
                    ("<=", Operator::Le),
                    ("!=", Operator::Ne),
                    ("==", Operator::Eq),
                    (">", Operator::Gt),
                    ("<", Operator::Lt),
                    ("=", Operator::Eq),
                ]
                .into_iter()
                .find_map(|(prefix, op)| term.strip_prefix(prefix).map(|value| (op, value)))
                .unwrap_or((Operator::Eq, term));
                let (value, suffix) = split_unit(value);
                terms.push(Term::new(
                    operator,
                    Number::parse(value, suffix, unit, radix)?,
                    suffix.is_some(),
                ));
            }
            groups.push(terms);
        }
        Ok(Self(groups))
    }
    pub fn matches(&self, value: Number) -> bool {
        self.0.iter().any(|terms| {
            terms
                .iter()
                .all(|term| term.operator.matches(value.compare(term.number)))
        })
    }
    pub fn ticks_only(&self) -> bool {
        self.0.iter().flatten().all(|term| term.ticks)
    }

    pub fn matches_clock(
        &self,
        hundredths: Option<i128>,
        ticks: u64,
        include_missing: bool,
    ) -> bool {
        let cycles = hundredths.map(|n| {
            if n % 100 == 0 {
                Number::new(n / 100, 0)
            } else {
                Number::new(n, -2)
            }
        });
        let ticks = Number::new(i128::from(ticks), 0);
        self.0.iter().any(|terms| {
            terms.iter().all(|term| {
                let value = if term.ticks { Some(ticks) } else { cycles };
                value.map_or(include_missing, |v| {
                    term.operator.matches(v.compare(term.number))
                })
            })
        })
    }

    pub fn matches_real(&self, value: f64) -> bool {
        value.is_finite()
            && self.0.iter().any(|terms| {
                terms.iter().all(|term| {
                    value
                        .partial_cmp(&term.real)
                        .is_some_and(|order| term.operator.matches(order))
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_filters_reject_signs_after_a_base_prefix() {
        for input in [
            "-0x-10",
            "0b+1",
            "0d-1",
            "-0x-80000000000000000000000000000000",
        ] {
            assert!(Expression::compile(input, None).is_err(), "{input}");
        }
    }

    #[test]
    fn named_time_units_accept_ticks_without_assuming_seconds() {
        let cycles = Unit {
            timescale: 0,
            name: Some("cycles".into()),
        };
        assert!(
            Expression::compile("> 100 ticks", Some(&cycles))
                .unwrap()
                .matches(Number::new(101, 0))
        );
        assert!(
            Expression::compile("100..500 ticks", Some(&cycles))
                .unwrap()
                .matches(Number::new(100, 0))
        );
        assert!(Expression::compile("= 100 ns", Some(&cycles)).is_err());
    }

    #[test]
    fn expressions_preserve_integer_precision_and_time_units() {
        let e = Expression::compile("> 9007199254740992 AND <= 0x20000000000001 OR -4..-2", None)
            .unwrap();
        assert!(e.matches(Number::new(9_007_199_254_740_993, 0)));
        assert!(!e.matches(Number::new(9_007_199_254_740_992, 0)));
        assert!(e.matches(Number::new(-3, 0)));
        assert!(
            Expression::compile(
                "= 0.1 us",
                Some(&Unit {
                    timescale: -9,
                    name: None
                })
            )
            .unwrap()
            .matches(Number::new(100, 0))
        );
        assert!(
            Expression::compile("1e-3..2", None)
                .unwrap()
                .matches(Number::new(1, -2))
        );
        assert_eq!(
            Number::new(3, 1).compare(Number::new(30, 0)),
            Ordering::Equal
        );
        assert_eq!(
            Number::new(i128::MAX, i64::MAX).compare(Number::new(99, i64::MAX)),
            Ordering::Greater
        );
        assert!(
            Expression::compile(
                "100..500 ns",
                Some(&Unit {
                    timescale: -12,
                    name: None
                })
            )
            .unwrap()
            .matches(Number::new(100_000, 0))
        );
        assert!(
            !Expression::compile(
                "100..500 ns",
                Some(&Unit {
                    timescale: -12,
                    name: None
                })
            )
            .unwrap()
            .matches(Number::new(99_999, 0))
        );
        assert!(Expression::compile("> 2 ns", None).is_err());
        assert!(Expression::compile("2..1", None).is_err());
        assert!(Expression::compile(">=", None).is_err());
        assert!(Expression::compile("1 AND", None).is_err());
    }
}
