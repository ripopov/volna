//! Raw transaction records and catalog.

pub(super) mod attributes;
pub mod comparison;
pub use attributes::TransactionAttributes;
mod shared;
pub use shared::SharedValue;

use serde::{Deserialize, Serialize};
pub use vtr::{SpanKind, Status};

pub const DEFAULT_LANE: &str = "0";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransactionRef(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackRef(pub u32);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AttributeValue {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Text(String),
    Bytes(Vec<u8>),
    Logic {
        width: u64,
        states: u8,
        data: Vec<u8>,
    },
    Time(u64),
    Enum {
        value: i128,
        name: String,
    },
    Pointer(u64),
    Fixed {
        raw: i64,
        scale: i64,
    },
    UFixed {
        raw: u64,
        scale: i64,
    },
    List(Vec<AttributeValue>),
    Map(Attributes),
    Shared(SharedValue),
}

impl PartialEq for AttributeValue {
    fn eq(&self, other: &Self) -> bool {
        use comparison::{Comparison, References, Step};
        if !matches!(self, Self::List(_) | Self::Map(_) | Self::Shared(_)) {
            return self.scalar_eq(other);
        }
        Comparison::new(self, other, References::Preserve).all(|step| match step {
            Step::Value(a, b) => a.scalar_eq(b),
            Step::Key(a, b) => a == b,
            Step::Length(a, b) => a == b,
            Step::Progress => true,
        })
    }
}

impl AttributeValue {
    #[must_use]
    pub fn shared(value: Self) -> Self {
        Self::Shared(SharedValue::new(value))
    }

    fn scalar_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::U64(a), Self::U64(b))
            | (Self::Time(a), Self::Time(b))
            | (Self::Pointer(a), Self::Pointer(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (
                Self::Logic {
                    width: a_width,
                    states: a_states,
                    data: a,
                },
                Self::Logic {
                    width: b_width,
                    states: b_states,
                    data: b,
                },
            ) => a_width == b_width && a_states == b_states && a == b,
            (
                Self::Enum {
                    value: a,
                    name: a_name,
                },
                Self::Enum {
                    value: b,
                    name: b_name,
                },
            ) => a == b && a_name == b_name,
            (
                Self::Fixed {
                    raw: a,
                    scale: a_scale,
                },
                Self::Fixed {
                    raw: b,
                    scale: b_scale,
                },
            ) => a == b && a_scale == b_scale,
            (
                Self::UFixed {
                    raw: a,
                    scale: a_scale,
                },
                Self::UFixed {
                    raw: b,
                    scale: b_scale,
                },
            ) => a == b && a_scale == b_scale,
            _ => false,
        }
    }

    #[must_use]
    pub fn resolved(&self) -> &Self {
        let mut value = self;
        while let Self::Shared(shared) = value {
            value = shared;
        }
        value
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttributeType {
    Null,
    Bool,
    I64,
    U64,
    F64,
    Text,
    Bytes,
    Logic,
    Time,
    Enum,
    Pointer,
    Fixed,
    UFixed,
    List,
    Map,
    Mixed,
}

impl AttributeType {
    #[must_use]
    pub fn of(value: &AttributeValue) -> Self {
        match value.resolved() {
            AttributeValue::Shared(_) => unreachable!("resolved value"),
            AttributeValue::Null => Self::Null,
            AttributeValue::Bool(_) => Self::Bool,
            AttributeValue::I64(_) => Self::I64,
            AttributeValue::U64(_) => Self::U64,
            AttributeValue::F64(_) => Self::F64,
            AttributeValue::Text(_) => Self::Text,
            AttributeValue::Bytes(_) => Self::Bytes,
            AttributeValue::Logic { .. } => Self::Logic,
            AttributeValue::Time(_) => Self::Time,
            AttributeValue::Enum { .. } => Self::Enum,
            AttributeValue::Pointer(_) => Self::Pointer,
            AttributeValue::Fixed { .. } => Self::Fixed,
            AttributeValue::UFixed { .. } => Self::UFixed,
            AttributeValue::List(_) => Self::List,
            AttributeValue::Map(_) => Self::Map,
        }
    }
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "bool",
            Self::I64 => "i64",
            Self::U64 => "u64",
            Self::F64 => "f64",
            Self::Text => "str",
            Self::Bytes => "bytes",
            Self::Logic => "logic",
            Self::Time => "time",
            Self::Enum => "enum",
            Self::Pointer => "pointer",
            Self::Fixed => "fixed",
            Self::UFixed => "ufixed",
            Self::List => "list",
            Self::Map => "map",
            Self::Mixed => "Mixed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttributeSummary {
    pub key: String,
    pub value_type: AttributeType,
    pub example_row: usize,
    pub rows: usize,
}

pub type Attributes = Vec<(String, AttributeValue)>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: TrackRef,
    pub path: Vec<String>,
    pub kind: String,
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransactionAttribute {
    pub key: smol_str::SmolStr,
    pub value: AttributeValue,
}

impl TransactionAttribute {
    pub(super) fn key_bytes(&self) -> u64 {
        if self.key.is_heap_allocated() {
            (self.key.len() + 2 * size_of::<usize>()) as u64
        } else {
            0
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransactionEvent {
    pub id: TransactionRef,
    /// Located source; embedded activity has no generator.
    pub generator: Option<TrackRef>,
    pub time: u64,
    pub name: smol_str::SmolStr,
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransactionStage {
    pub id: TransactionRef,
    /// Located source; embedded activity has no generator.
    pub generator: Option<TrackRef>,
    pub name: smol_str::SmolStr,
    pub lane: smol_str::SmolStr,
    pub begin: u64,
    pub end: Option<u64>,
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Transaction {
    pub id: TransactionRef,
    pub generator: TrackRef,
    pub begin: u64,
    pub end: u64,
    #[serde(with = "status_code")]
    pub status: Status,
    #[serde(with = "kind_code")]
    pub kind: SpanKind,
    pub parent: Option<TransactionRef>,
    pub attributes: TransactionAttributes,
    pub events: Vec<TransactionEvent>,
    pub stages: Vec<TransactionStage>,
}

impl Transaction {
    pub fn attributes_mut(&mut self) -> &mut Vec<TransactionAttribute> {
        self.attributes.make_mut()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Relation {
    pub kind: String,
    pub from: TransactionRef,
    pub to: TransactionRef,
    pub attributes: Attributes,
}

macro_rules! wire_code {
    ($module:ident, $ty:ident) => {
        mod $module {
            use super::*;
            pub fn serialize<S: serde::Serializer>(
                value: &$ty,
                serializer: S,
            ) -> Result<S::Ok, S::Error> {
                serializer.serialize_u8(*value as u8)
            }
            pub fn deserialize<'de, D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> Result<$ty, D::Error> {
                let value = u8::deserialize(deserializer)?;
                $ty::try_from(value).map_err(serde::de::Error::custom)
            }
        }
    };
}
wire_code!(status_code, Status);
wire_code!(kind_code, SpanKind);
