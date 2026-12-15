//! Decode VTR attributes and typed payloads into viewer values.

use super::loaded_tracks::DecodeBudget;
use super::transactions::{AttributeValue, Attributes, SharedValue, TransactionAttribute};
use super::vtr_source::LocalReader;
use anyhow::Context as _;
use vtr::{
    Reader, Value,
    schema::{Primitive, TypeKind},
};

fn value(reader: &LocalReader, value: &Value) -> AttributeValue {
    project_value(reader, &reader.values, value)
}

pub(super) fn project_value(
    reader: &Reader,
    shared: &[SharedValue],
    value: &Value,
) -> AttributeValue {
    match value {
        Value::Ref(id) => AttributeValue::Shared(shared[id.0 as usize].clone()),
        Value::List(values) => AttributeValue::List(
            values
                .iter()
                .map(|item| project_value(reader, shared, item))
                .collect(),
        ),
        Value::Map(values) => AttributeValue::Map(
            values
                .iter()
                .map(|attr| {
                    (
                        reader.string(attr.key).expect("attribute name").into(),
                        project_value(reader, shared, &attr.value),
                    )
                })
                .collect(),
        ),
        scalar => project_scalar(reader, scalar.clone()),
    }
}

fn project_scalar(reader: &Reader, value: Value) -> AttributeValue {
    match value {
        Value::Null => AttributeValue::Null,
        Value::Bool(x) => AttributeValue::Bool(x),
        Value::I8(x) => AttributeValue::I64(i64::from(x)),
        Value::I16(x) => AttributeValue::I64(i64::from(x)),
        Value::I32(x) => AttributeValue::I64(i64::from(x)),
        Value::I64(x) => AttributeValue::I64(x),
        Value::U8(x) => AttributeValue::U64(u64::from(x)),
        Value::U16(x) => AttributeValue::U64(u64::from(x)),
        Value::U32(x) => AttributeValue::U64(u64::from(x)),
        Value::U64(x) => AttributeValue::U64(x),
        Value::F32(x) => AttributeValue::F64(f64::from(x)),
        Value::F64(x) => AttributeValue::F64(x),
        Value::Str(x) => AttributeValue::Text(reader.string(x).expect("validated string").into()),
        Value::Text(x) => AttributeValue::Text(x),
        Value::Bytes(x) => AttributeValue::Bytes(x),
        Value::Bits { width, data } => AttributeValue::Logic {
            width,
            states: 2,
            data,
        },
        Value::Logic { width, data } => AttributeValue::Logic {
            width,
            states: 4,
            data,
        },
        Value::Logic9 { width, data } => AttributeValue::Logic {
            width,
            states: 9,
            data,
        },
        Value::Time(x) => AttributeValue::Time(x),
        Value::Enum { value, name } => AttributeValue::Enum {
            value: i128::from(value),
            name: reader.string(name).expect("enum label").into(),
        },
        Value::Pointer(x) => AttributeValue::Pointer(x),
        Value::Fixed { raw, scale } => AttributeValue::Fixed { raw, scale },
        Value::UFixed { raw, scale } => AttributeValue::UFixed { raw, scale },
        Value::List(_) | Value::Map(_) | Value::Ref(_) => unreachable!("expected a scalar"),
    }
}

pub(super) fn attributes(reader: &LocalReader, attrs: &[vtr::Attribute]) -> Attributes {
    attrs
        .iter()
        .map(|attr| {
            (
                reader.string(attr.key).expect("attribute name").into(),
                value(reader, &attr.value),
            )
        })
        .collect()
}

pub(super) fn reserve_attributes(
    reader: &LocalReader,
    attrs: &[vtr::Attribute],
    budget: &mut DecodeBudget,
) -> anyhow::Result<()> {
    fn storage(reader: &LocalReader, value: &Value) -> anyhow::Result<usize> {
        Ok(match value {
            Value::Text(text) => text.len(),
            Value::Bytes(data)
            | Value::Bits { data, .. }
            | Value::Logic { data, .. }
            | Value::Logic9 { data, .. } => data.len(),
            Value::Str(id) | Value::Enum { name: id, .. } => reader.string(*id)?.len(),
            Value::List(items) => {
                let mut bytes = items.len() * size_of::<AttributeValue>();
                for item in items {
                    bytes = bytes.saturating_add(storage(reader, item)?);
                }
                bytes
            }
            Value::Map(fields) => fields_storage(reader, fields)?,
            _ => 0,
        })
    }

    fn fields_storage(reader: &LocalReader, fields: &[vtr::Attribute]) -> anyhow::Result<usize> {
        let mut bytes = fields.len() * size_of::<(String, AttributeValue)>();
        for field in fields {
            bytes = bytes
                .saturating_add(reader.string(field.key)?.len())
                .saturating_add(storage(reader, &field.value)?);
        }
        Ok(bytes)
    }

    budget.reserve(fields_storage(reader, attrs)?)
}

struct PayloadBudget<'a, 'b> {
    remaining: usize,
    record: &'a mut DecodeBudget<'b>,
}

impl PayloadBudget<'_, '_> {
    fn spend(&mut self, bytes: usize) -> anyhow::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .context("typed payload exceeds the viewer allocation limit")?;
        self.record.reserve(bytes)
    }
}

fn payload_value(
    reader: &LocalReader,
    payload: &vtr::PayloadView,
    budget: &mut PayloadBudget,
) -> anyhow::Result<AttributeValue> {
    let datatype = payload.schema().get(payload.datatype())?;
    match &datatype.kind {
        TypeKind::Struct(fields) => {
            budget.spend(
                fields
                    .len()
                    .checked_mul(std::mem::size_of::<(String, AttributeValue)>())
                    .context("payload size overflow")?,
            )?;
            let mut values = Vec::new();
            values.try_reserve_exact(fields.len())?;
            for (field, child) in fields.iter().zip(payload.children()?) {
                budget.spend(field.name.len())?;
                values.push((field.name.clone(), payload_value(reader, &child?, budget)?));
            }
            Ok(AttributeValue::Map(values))
        }
        TypeKind::Array { .. } | TypeKind::Sequence { .. } => {
            let count = payload.len()?;
            budget.spend(
                count
                    .checked_mul(std::mem::size_of::<AttributeValue>())
                    .context("payload size overflow")?,
            )?;
            let mut values = Vec::new();
            values.try_reserve_exact(count)?;
            for child in payload.children()? {
                values.push(payload_value(reader, &child?, budget)?);
            }
            Ok(AttributeValue::List(values))
        }
        TypeKind::Enum { values, .. } => {
            let scalar = payload.scalar()?;
            let (number, bits) = match scalar {
                Value::I8(x) => (i128::from(x), x as u64),
                Value::I16(x) => (i128::from(x), x as u64),
                Value::I32(x) => (i128::from(x), x as u64),
                Value::I64(x) => (i128::from(x), x as u64),
                Value::U8(x) => (i128::from(x), u64::from(x)),
                Value::U16(x) => (i128::from(x), u64::from(x)),
                Value::U32(x) => (i128::from(x), u64::from(x)),
                Value::U64(x) => (i128::from(x), x),
                _ => anyhow::bail!("enum has a noninteger base"),
            };
            let name = values
                .iter()
                .find(|entry| entry.value == bits)
                .map_or("", |entry| entry.name.as_str());
            budget.spend(name.len())?;
            Ok(AttributeValue::Enum {
                value: number,
                name: name.into(),
            })
        }
        TypeKind::Scalar(primitive) => {
            if matches!(
                primitive,
                Primitive::Text
                    | Primitive::Bytes
                    | Primitive::Bits
                    | Primitive::Logic
                    | Primitive::Logic9
            ) {
                budget.spend(payload.bytes().len())?;
            }
            let scalar = payload.scalar()?;
            if let Value::Str(id) = &scalar {
                budget.spend(reader.string(*id)?.len())?;
            }
            Ok(project_scalar(reader, scalar))
        }
    }
}

pub(super) fn record_label(
    reader: &LocalReader,
    attrs: &[vtr::Attribute],
    payload: vtr::PayloadView,
    budget: &mut DecodeBudget,
) -> anyhow::Result<Option<String>> {
    let mut copy = |text: &str| {
        budget.reserve(text.len())?;
        Ok(Some(text.to_owned()))
    };
    for attr in attrs {
        if reader.string(attr.key)? == "vtr.label" {
            match reader.resolve_value(&attr.value)? {
                Value::Text(label) => return copy(label),
                Value::Str(label) => return copy(reader.string(*label)?),
                _ => {}
            }
        }
    }
    let TypeKind::Struct(fields) = &payload.schema().get(payload.datatype())?.kind else {
        return Ok(None);
    };
    let Some(field) = fields.iter().find(|field| field.name == "vtr.label") else {
        return Ok(None);
    };
    match payload.schema().get(field.datatype)?.kind {
        TypeKind::Scalar(Primitive::Text) => {
            let field = payload.field("vtr.label")?;
            budget.reserve(field.bytes().len())?;
            let Value::Text(label) = field.scalar()? else {
                unreachable!("text field")
            };
            Ok(Some(label))
        }
        TypeKind::Scalar(Primitive::Str) => {
            let Value::Str(id) = payload.field("vtr.label")?.scalar()? else {
                unreachable!("interned string field")
            };
            copy(reader.string(id)?)
        }
        _ => Ok(None),
    }
}

pub(super) fn record_attributes(
    reader: &LocalReader,
    attributes: &[vtr::Attribute],
    kind: Option<vtr::RecordKind>,
    payload: vtr::PayloadView,
    record: &mut DecodeBudget,
) -> anyhow::Result<Vec<TransactionAttribute>> {
    reserve_attributes(reader, attributes, record)?;
    let mut budget = PayloadBudget {
        remaining: vtr::schema::DEFAULT_PAYLOAD_LIMIT,
        record,
    };
    let payload = payload_value(reader, &payload, &mut budget)?;
    let fields = match &payload {
        AttributeValue::Map(fields) => fields.len(),
        AttributeValue::Null => 0,
        _ => 1,
    };
    record.reserve((fields + usize::from(kind.is_some())) * size_of::<TransactionAttribute>())?;
    let mut attrs = Vec::with_capacity(attributes.len() + usize::from(kind.is_some()) + fields);
    for attribute in attributes {
        let key = reader.string(attribute.key)?;
        let value = value(reader, &attribute.value);
        attrs.push(TransactionAttribute {
            key: if key == "vtr.label" && matches!(value.resolved(), AttributeValue::Text(_)) {
                key.into()
            } else {
                smol_str::format_smolstr!("attributes.{key}")
            },
            value,
        });
    }
    if let Some(kind) = kind {
        attrs.push(TransactionAttribute {
            key: "record.kind".into(),
            value: AttributeValue::Text(
                match kind {
                    vtr::RecordKind::Transaction => "transaction",
                    vtr::RecordKind::Clock => "clock",
                    vtr::RecordKind::Event => "event",
                    vtr::RecordKind::Stage => "stage",
                    vtr::RecordKind::Log => "log",
                    vtr::RecordKind::EmbeddedEvent => "embedded event",
                    vtr::RecordKind::EmbeddedStage => "embedded stage",
                }
                .into(),
            ),
        });
    }
    match payload {
        AttributeValue::Map(fields) => {
            attrs.extend(fields.into_iter().map(|(key, value)| TransactionAttribute {
                key: if key == "vtr.label" && matches!(value.resolved(), AttributeValue::Text(_)) {
                    key.into()
                } else {
                    smol_str::format_smolstr!("payload.{key}")
                },
                value,
            }));
        }
        AttributeValue::Null => {}
        value => attrs.push(TransactionAttribute {
            key: "payload".into(),
            value,
        }),
    }
    Ok(attrs)
}
