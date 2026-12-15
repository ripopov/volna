//! Project typed records and interned metadata into viewer values.

use super::loaded_tracks::{
    GeneratorRows, LoadedGenerator, LoadedRelation, LoadedTrack, TransactionLocation,
};
use super::transactions::{
    AttributeValue, Attributes, DEFAULT_LANE, Relation, SharedValue, Track, TrackRef, Transaction,
    TransactionAttribute, TransactionEvent, TransactionRef, TransactionStage,
};
use super::vtr_source::LocalReader;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vtr::{NodeData, Reader, Value, schema::TypeKind};

pub(super) fn load_track(
    reader: &LocalReader,
    track: TrackRef,
    preview: Option<&GeneratorRows>,
) -> anyhow::Result<LoadedTrack> {
    let mut records = scan_blocks(reader, track, |blocks| {
        let mut owners = Vec::new();
        for block in blocks {
            block.visit(|record| {
                owners.push(record);
                true
            })?;
        }
        let with_children: Vec<_> = owners
            .iter()
            .filter(|r| !r.child_blocks().is_empty())
            .cloned()
            .collect();
        let mut expansions = reader.expand_many(&with_children)?.into_iter();
        owners
            .iter()
            .map(|record| {
                let activity = (!record.child_blocks().is_empty()).then(|| {
                    expansions
                        .next()
                        .expect("one expansion per requested owner")
                });
                transaction(reader, record, activity, preview)
            })
            .collect()
    })?;
    let mut stage_owners = HashSet::new();
    let mut result = Ok(());
    reader.records(
        vtr::RecordQuery {
            generator: Some(track.0),
            ..Default::default()
        },
        |record| {
            if record.kind() == vtr::RecordKind::Stage
                && let Some(parent) = record.parent()
            {
                stage_owners.insert(TransactionRef(parent));
            }
            result = transaction(reader, &record, None, None).map(|row| records.push(row));
            result.is_ok()
        },
    )?;
    result?;
    let mut rows = GeneratorRows::new(track, records)?;
    if let Some(preview) = preview {
        anyhow::ensure!(
            preview.transactions().len() == rows.transactions().len(),
            "table row count changed"
        );
        rows.shared_reservation
            .clone_from(&preview.shared_reservation);
    }
    let mut external_sources = HashMap::new();
    let mut parent_labels = HashMap::new();
    let mut external = HashSet::new();
    for record in rows.transactions() {
        if let Some(parent) = record.parent
            && rows.record_generator(parent).is_none()
        {
            external.insert(parent);
        }
    }
    let mut incident = Vec::new();
    let mut ordinal = 0;
    reader.scan_relations(|edge| {
        let id = ordinal;
        ordinal += 1;
        if rows.record_generator(TransactionRef(edge.source)).is_some()
            || rows
                .record_generator(TransactionRef(edge.destination))
                .is_some()
        {
            for endpoint in [edge.source, edge.destination] {
                if rows.record_generator(TransactionRef(endpoint)).is_none() {
                    external.insert(TransactionRef(endpoint));
                }
            }
            incident.push((id, relation(reader, edge)));
        }
        true
    })?;
    let external: Vec<_> = external.into_iter().collect();
    let mut embedded = HashMap::<_, Vec<_>>::new();
    reference_summaries(
        reader,
        &external.iter().map(|id| id.0).collect::<Vec<_>>(),
        |index, record| {
            let id = external[index];
            if let Some(generator) = record.generator() {
                external_sources.insert(id, TrackRef(generator));
                if stage_owners.contains(&id)
                    && let Some(label) =
                        record_label(reader, record.attributes(), record.payload())?
                {
                    parent_labels.insert(id, label);
                }
            } else if let Some(parent) = record.parent() {
                embedded.entry(parent).or_default().push(id);
            }
            Ok(())
        },
    )?;
    let parents: Vec<_> = embedded.keys().copied().collect();
    reference_summaries(reader, &parents, |index, record| {
        for &id in &embedded[&parents[index]] {
            if let Some(source) = record.generator() {
                external_sources.insert(id, TrackRef(source));
            }
            if stage_owners.contains(&id)
                && let Some(label) = record_label(reader, record.attributes(), record.payload())?
            {
                parent_labels.insert(id, label);
            }
        }
        Ok(())
    })?;
    let source = |id| {
        rows.record_generator(id)
            .or_else(|| external_sources.get(&id).copied())
    };
    let edges = incident
        .into_iter()
        .map(|(id, relation)| LoadedRelation {
            id,
            from_generator: source(relation.from),
            to_generator: source(relation.to),
            relation,
        })
        .collect();
    let parents = rows
        .transactions()
        .iter()
        .filter_map(|record| {
            record.parent.map(|parent| {
                (
                    record.id,
                    TransactionLocation {
                        transaction: parent,
                        generator: source(parent),
                    },
                )
            })
        })
        .collect();
    let generator = LoadedGenerator::from_rows(rows, parents, edges, parent_labels)?;
    Ok(LoadedTrack {
        track,
        generators: vec![Arc::new(generator)],
    })
}

fn reference_summaries(
    reader: &Reader,
    ids: &[u64],
    mut visit: impl FnMut(usize, vtr::RecordSummary) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut result = Ok(());
    reader.summaries(ids, |index, record| {
        result = visit(index, record);
        result.is_ok()
    })?;
    result
}

pub(super) fn value(reader: &LocalReader, value: &Value) -> AttributeValue {
    project_value(reader, &reader.values, value)
}

pub(super) fn project_value(
    reader: &Reader,
    shared: &[SharedValue],
    value: &Value,
) -> AttributeValue {
    match value {
        Value::Ref(id) => AttributeValue::Shared(shared[id.0 as usize].clone()),
        Value::Null => AttributeValue::Null,
        Value::Bool(x) => AttributeValue::Bool(*x),
        Value::I8(x) => AttributeValue::I64(i64::from(*x)),
        Value::I16(x) => AttributeValue::I64(i64::from(*x)),
        Value::I32(x) => AttributeValue::I64(i64::from(*x)),
        Value::I64(x) => AttributeValue::I64(*x),
        Value::U8(x) => AttributeValue::U64(u64::from(*x)),
        Value::U16(x) => AttributeValue::U64(u64::from(*x)),
        Value::U32(x) => AttributeValue::U64(u64::from(*x)),
        Value::U64(x) => AttributeValue::U64(*x),
        Value::F32(x) => AttributeValue::F64(f64::from(*x)),
        Value::F64(x) => AttributeValue::F64(*x),
        Value::Str(x) => AttributeValue::Text(reader.string(*x).expect("validated string").into()),
        Value::Text(x) => AttributeValue::Text(x.clone()),
        Value::Bytes(x) => AttributeValue::Bytes(x.clone()),
        Value::Bits { width, data } => AttributeValue::Logic {
            width: *width,
            states: 2,
            data: data.clone(),
        },
        Value::Logic { width, data } => AttributeValue::Logic {
            width: *width,
            states: 4,
            data: data.clone(),
        },
        Value::Logic9 { width, data } => AttributeValue::Logic {
            width: *width,
            states: 9,
            data: data.clone(),
        },
        Value::Time(x) => AttributeValue::Time(*x),
        Value::Enum { value, name } => AttributeValue::Enum {
            value: i128::from(*value),
            name: reader.string(*name).expect("enum label").into(),
        },
        Value::Pointer(x) => AttributeValue::Pointer(*x),
        Value::Fixed { raw, scale } => AttributeValue::Fixed {
            raw: *raw,
            scale: *scale,
        },
        Value::UFixed { raw, scale } => AttributeValue::UFixed {
            raw: *raw,
            scale: *scale,
        },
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

pub(super) fn tracks(reader: &LocalReader) -> Vec<Track> {
    reader
        .declarations()
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(id, node)| {
            let NodeData::Generator { kind, .. } = node.data else {
                return None;
            };
            let mut path = vec![reader.string(node.name).expect("generator name").into()];
            let mut parent = node.parent;
            while let Some(id) = parent {
                let ancestor = reader.node(id).expect("ancestor");
                path.push(reader.string(ancestor.name).expect("ancestor name").into());
                parent = ancestor.parent;
            }
            path.reverse();
            Some(Track {
                id: TrackRef(id as u32),
                path,
                kind: reader.string(kind).expect("generator kind").into(),
                attributes: attributes(reader, &node.attributes),
            })
        })
        .collect()
}

fn spend(budget: &mut usize, bytes: usize) -> anyhow::Result<()> {
    *budget = budget
        .checked_sub(bytes)
        .ok_or_else(|| anyhow::anyhow!("typed payload exceeds the viewer allocation limit"))?;
    Ok(())
}

fn payload_value(
    reader: &LocalReader,
    payload: &vtr::PayloadView,
    budget: &mut usize,
) -> anyhow::Result<AttributeValue> {
    let datatype = payload.schema().get(payload.datatype())?;
    match &datatype.kind {
        TypeKind::Struct(fields) => {
            spend(
                budget,
                fields
                    .len()
                    .checked_mul(std::mem::size_of::<(String, AttributeValue)>())
                    .context("payload size overflow")?,
            )?;
            let mut values = Vec::new();
            values.try_reserve_exact(fields.len())?;
            for (field, child) in fields.iter().zip(payload.children()?) {
                spend(budget, field.name.len())?;
                values.push((field.name.clone(), payload_value(reader, &child?, budget)?));
            }
            Ok(AttributeValue::Map(values))
        }
        TypeKind::Array { .. } | TypeKind::Sequence { .. } => {
            let count = payload.len()?;
            spend(
                budget,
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
            spend(budget, name.len())?;
            Ok(AttributeValue::Enum {
                value: number,
                name: name.into(),
            })
        }
        TypeKind::Scalar(_) => {
            spend(budget, payload.bytes().len())?;
            Ok(value(reader, &payload.scalar()?))
        }
    }
}

use anyhow::Context as _;

fn record_label(
    reader: &LocalReader,
    attrs: &[vtr::Attribute],
    payload: vtr::PayloadView,
) -> anyhow::Result<Option<String>> {
    for attr in attrs {
        if reader.string(attr.key)? == "vtr.label" {
            match reader.resolve_value(&attr.value)? {
                Value::Text(label) => return Ok(Some(label.clone())),
                Value::Str(label) => return Ok(Some(reader.string(*label)?.to_owned())),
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
    if !matches!(
        payload.schema().get(field.datatype)?.kind,
        TypeKind::Scalar(vtr::schema::Primitive::Text | vtr::schema::Primitive::Str)
    ) {
        return Ok(None);
    }
    match payload.field("vtr.label")?.scalar()? {
        Value::Text(label) => Ok(Some(label)),
        Value::Str(label) => Ok(Some(reader.string(label)?.to_owned())),
        _ => unreachable!("label has a text schema"),
    }
}

fn record_attributes(
    reader: &LocalReader,
    attributes: &[vtr::Attribute],
    kind: Option<vtr::RecordKind>,
    payload: vtr::PayloadView,
) -> anyhow::Result<Vec<TransactionAttribute>> {
    let mut budget = vtr::schema::DEFAULT_PAYLOAD_LIMIT;
    let payload = payload_value(reader, &payload, &mut budget)?;
    let fields = match &payload {
        AttributeValue::Map(fields) => fields.len(),
        AttributeValue::Null => 0,
        _ => 1,
    };
    let mut attrs = Vec::with_capacity(attributes.len() + usize::from(kind.is_some()) + fields);
    for attribute in attributes {
        let key = reader.string(attribute.key)?;
        let value = value(reader, &attribute.value);
        attrs.push(TransactionAttribute {
            key: if key == "vtr.label" && matches!(value.resolved(), AttributeValue::Text(_)) {
                key.into()
            } else {
                format!("attributes.{key}")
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
                    key
                } else {
                    format!("payload.{key}")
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

fn table_row(
    reader: &LocalReader,
    record: &vtr::RecordSummary,
    formatted_log: bool,
) -> anyhow::Result<Transaction> {
    let payload = record.payload();
    let payload = if formatted_log {
        payload.field("value")?
    } else {
        payload
    };
    let attrs = record_attributes(reader, record.attributes(), Some(record.kind()), payload)?;
    Ok(Transaction {
        id: TransactionRef(record.id()),
        generator: TrackRef(record.generator().context("record has no source")?),
        begin: record.begin(),
        end: record.end(),
        status: record.status(),
        kind: record.span_kind(),
        parent: record.parent().map(TransactionRef),
        attributes: attrs.into(),
        events: Vec::new(),
        stages: Vec::new(),
    })
}

fn scan_blocks(
    reader: &LocalReader,
    track: TrackRef,
    scan: impl Fn(&[vtr::trace::TransactionBlock<'_>]) -> anyhow::Result<Vec<Transaction>> + Sync + Send,
) -> anyhow::Result<Vec<Transaction>> {
    let blocks: Vec<_> = reader.transaction_blocks(track.0).collect();
    if blocks.len() <= 1 {
        return scan(&blocks);
    }
    // Nearby owners often share child pages. Batch them for expand_many while
    // bounding the temporary owner and expansion vectors on long recordings.
    let batch = blocks
        .len()
        .div_ceil(rayon::current_num_threads() * 4)
        .clamp(1, 64);
    let chunks: Vec<_> = blocks
        .par_chunks(batch)
        .map(scan)
        .collect::<anyhow::Result<_>>()?;
    let mut rows = Vec::with_capacity(chunks.iter().map(Vec::len).sum());
    for chunk in chunks {
        rows.extend(chunk);
    }
    Ok(rows)
}

pub(super) fn load_table(reader: &LocalReader, track: TrackRef) -> anyhow::Result<GeneratorRows> {
    let rows = scan_blocks(reader, track, |blocks| {
        let mut rows = Vec::new();
        for block in blocks {
            let mut result = Ok(());
            block.summaries(|record| {
                result = table_row(reader, &record, false).map(|row| rows.push(row));
                result.is_ok()
            })?;
            result?;
        }
        Ok(rows)
    })?;
    GeneratorRows::new(track, rows)
}

fn transaction(
    reader: &LocalReader,
    record: &vtr::Record,
    activity: Option<vtr::trace::Expansion>,
    preview: Option<&GeneratorRows>,
) -> anyhow::Result<Transaction> {
    let formatted_log = record.kind() == vtr::RecordKind::Log
        && vtr::logging::metadata(reader, record.datatype())?.is_some();
    let mut transaction = match preview {
        Some(rows) => rows
            .transaction(TransactionRef(record.id()))
            .context("transaction missing from table")?
            .clone(),
        None => table_row(reader, &record.clone().into(), formatted_log)?,
    };
    if formatted_log {
        let attrs = transaction.attributes_mut();
        let datatype = record.datatype();
        let declaration = reader.declarations().types.get(datatype)?;
        attrs.push(TransactionAttribute {
            key: "log.datatype".into(),
            value: AttributeValue::U64(u64::from(datatype)),
        });
        attrs.extend(
            attributes(reader, &declaration.attributes)
                .into_iter()
                .map(|(key, value)| TransactionAttribute { key, value }),
        );
        let bytes = vtr::logging::format_log_bytes(reader, record)?;
        let message = match String::from_utf8(bytes) {
            Ok(text) => AttributeValue::Text(text),
            Err(error) => AttributeValue::Bytes(error.into_bytes()),
        };
        attrs.push(TransactionAttribute {
            key: "log.message".into(),
            value: message,
        });
    }
    transaction.events = record
        .events()
        .iter()
        .map(|event| TransactionEvent {
            id: TransactionRef(event.id),
            generator: None,
            time: event.time,
            name: reader.string(event.name).expect("event name").into(),
            attributes: attributes(reader, &event.attributes),
        })
        .collect();
    transaction.stages = record
        .stages()
        .iter()
        .map(|stage| TransactionStage {
            id: TransactionRef(stage.id),
            generator: None,
            name: reader.string(stage.name).expect("stage name").into(),
            lane: match reader.string(stage.lane).expect("stage lane") {
                "" => DEFAULT_LANE,
                lane => lane,
            }
            .into(),
            begin: stage.begin,
            end: stage.end,
            attributes: attributes(reader, &stage.attributes),
        })
        .collect();
    if let Some(activity) = activity {
        if !activity.missing_blocks.is_empty() {
            transaction.attributes_mut().push(TransactionAttribute {
                key: "record.missing_child_blocks".into(),
                value: AttributeValue::List(
                    activity
                        .missing_blocks
                        .into_iter()
                        .map(AttributeValue::U64)
                        .collect(),
                ),
            });
        }
        let events = activity
            .located
            .iter()
            .filter(|child| child.kind() == vtr::RecordKind::Event)
            .count();
        transaction.events.reserve_exact(events);
        transaction
            .stages
            .reserve_exact(activity.located.len() - events);
        for located in activity.located {
            let generator = TrackRef(located.generator().context("child has no source")?);
            let node = reader.node(vtr::NodeId(generator.0))?;
            let name = reader.string(node.name)?.into();
            let attributes =
                record_attributes(reader, located.attributes(), None, located.payload())?
                    .into_iter()
                    .map(|attr| (attr.key, attr.value))
                    .collect();
            match located.kind() {
                vtr::RecordKind::Event => transaction.events.push(TransactionEvent {
                    id: TransactionRef(located.id()),
                    generator: Some(generator),
                    time: located.begin(),
                    name,
                    attributes,
                }),
                vtr::RecordKind::Stage => transaction.stages.push(TransactionStage {
                    id: TransactionRef(located.id()),
                    generator: Some(generator),
                    name,
                    lane: DEFAULT_LANE.into(),
                    begin: located.begin(),
                    end: Some(located.end()),
                    attributes,
                }),
                _ => anyhow::bail!("unexpected located child kind"),
            }
        }
    }
    transaction
        .events
        .sort_unstable_by_key(|event| (event.time, event.id.0));
    transaction
        .stages
        .sort_unstable_by_key(|stage| (stage.begin, stage.id.0));
    Ok(transaction)
}

fn relation(reader: &LocalReader, edge: vtr::Relation) -> Relation {
    Relation {
        kind: reader.string(edge.kind).expect("relation kind").into(),
        from: TransactionRef(edge.source),
        to: TransactionRef(edge.destination),
        attributes: attributes(reader, &edge.attributes),
    }
}
