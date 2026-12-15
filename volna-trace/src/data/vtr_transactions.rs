//! Project typed records and interned metadata into viewer values.

use super::loaded_tracks::{
    DecodeBudget, Extent, GeneratorRows, LoadBudget, LoadedGenerator, LoadedRelation, LoadedTrack,
    TransactionLocation,
};
use super::transactions::attributes::AttributeEncoder;
use super::transactions::{
    AttributeValue, Attributes, DEFAULT_LANE, Relation, Track, TrackRef, Transaction,
    TransactionAttribute, TransactionEvent, TransactionRef, TransactionStage,
};
use super::vtr_source::LocalReader;
use super::vtr_values::{attributes, record_attributes, record_label, reserve_attributes};
use anyhow::Context as _;
use smol_str::SmolStr;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vtr::{NodeData, Reader};

// Child payloads can dwarf their owners. Stream them through a single pass
// so the budget can stop a load even in the middle of one owner's activity.
fn load_children(
    reader: &LocalReader,
    rows: &mut [Transaction],
    admission: &mut LoadBudget,
) -> anyhow::Result<()> {
    let parent = (rows.len() == 1).then(|| rows[0].id.0);
    admission.charge((rows.len() * 2 * size_of::<(u64, usize)>()) as u64)?;
    let mut owners = HashMap::new();
    owners.try_reserve(rows.len())?;
    owners.extend(rows.iter().enumerate().map(|(i, tx)| (tx.id.0, i)));
    let mut result = Ok(());
    reader.records(
        vtr::RecordQuery {
            parent,
            include_logs: false,
            ..Default::default()
        },
        |child| {
            let Some(&index) = child.parent().and_then(|id| owners.get(&id)) else {
                return true;
            };
            result = add_child(reader, &mut rows[index], &child, admission);
            result.is_ok()
        },
    )?;
    result?;
    for row in rows {
        sort_activity(row);
    }
    Ok(())
}

pub(super) fn load_track(
    reader: &LocalReader,
    track: TrackRef,
    preview: Option<&GeneratorRows>,
    budget: Option<&crate::remote::memory::MemoryBudget>,
) -> anyhow::Result<LoadedTrack> {
    let mut admission = LoadBudget::new(budget, preview)?;
    let mut child_blocks = None;
    let mut records = Vec::new();
    // VTR materializes a raw page before the callback can charge the decoded
    // values. Keep one scan per request, independent of the Rayon pool size.
    for block in reader.transaction_blocks(track.0) {
        let mut result = Ok(());
        block.visit(|record| {
            result = admission
                .decode_row(|budget| {
                    transaction(reader, &record, preview, &mut child_blocks, budget)
                })
                .map(|row| records.push(row));
            result.is_ok()
        })?;
        result?;
    }
    if child_blocks.is_some() {
        load_children(reader, &mut records, &mut admission)?;
    }
    let mut stage_owners = HashSet::new();
    let mut result: anyhow::Result<()> = Ok(());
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
            result = admission
                .decode_row(|budget| transaction(reader, &record, None, &mut child_blocks, budget))
                .map(|row| records.push(row));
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
    resolve_links(reader, rows, stage_owners, Extent::Complete, admission)
}

pub(super) fn load_record(
    reader: &LocalReader,
    track: TrackRef,
    id: TransactionRef,
    budget: Option<&crate::remote::memory::MemoryBudget>,
) -> anyhow::Result<LoadedTrack> {
    let mut admission = LoadBudget::new(budget, None)?;
    let mut owner = reader.lookup(id.0)?.context("missing record")?;
    if matches!(
        owner.kind(),
        vtr::RecordKind::EmbeddedEvent | vtr::RecordKind::EmbeddedStage
    ) {
        owner = reader
            .lookup(owner.parent().context("missing owner ID")?)?
            .context("missing owner")?;
    }
    anyhow::ensure!(
        owner.generator() == Some(track.0) && owner.kind() == vtr::RecordKind::Transaction,
        "transaction not found in generator"
    );
    let mut row =
        admission.decode_row(|budget| transaction(reader, &owner, None, &mut None, budget))?;
    if !owner.child_blocks().is_empty() {
        load_children(reader, std::slice::from_mut(&mut row), &mut admission)?;
    }
    let rows = GeneratorRows::new(track, vec![row])?;
    resolve_links(
        reader,
        rows,
        HashSet::new(),
        Extent::SingleRecord,
        admission,
    )
}

fn visit_relations(
    reader: &Reader,
    rows: &GeneratorRows,
    extent: Extent,
    mut visit: impl FnMut(u64, vtr::Relation) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let local = |id| rows.record_generator(TransactionRef(id)).is_some();
    let mut ordinal = 0;
    if extent == Extent::Complete {
        let mut result = Ok(());
        reader.scan_relations(|edge| {
            if local(edge.source) || local(edge.destination) {
                result = visit(ordinal, edge);
            }
            ordinal += 1;
            result.is_ok()
        })?;
        return result;
    }

    let row = &rows.transactions()[0];
    let endpoints = std::iter::once(row.id)
        .chain(row.events.iter().map(|event| event.id))
        .chain(row.stages.iter().map(|stage| stage.id));
    for id in endpoints {
        for incoming in [false, true] {
            let mut result = Ok(());
            reader.relations(id.0, incoming, |edge| {
                // Outgoing queries already reported internal links. Equal
                // parallel links must remain separate occurrences.
                if incoming && local(edge.source) {
                    return true;
                }
                result = visit(ordinal, edge);
                ordinal += 1;
                result.is_ok()
            })?;
            result?;
        }
    }
    Ok(())
}

fn resolve_links(
    reader: &LocalReader,
    rows: GeneratorRows,
    stage_owners: HashSet<TransactionRef>,
    extent: Extent,
    mut admission: LoadBudget,
) -> anyhow::Result<LoadedTrack> {
    let track = rows.generator();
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
    visit_relations(reader, &rows, extent, |id, edge| {
        let mut budget = admission.decoding();
        reserve_attributes(reader, &edge.attributes, &mut budget)?;
        let relation = relation(reader, edge);
        budget.finish_relation(&relation)?;
        for endpoint in [relation.from, relation.to] {
            if rows.record_generator(endpoint).is_none() {
                external.insert(endpoint);
            }
        }
        incident.push((id, relation));
        Ok(())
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
                    && let Some(label) = record_label(
                        reader,
                        record.attributes(),
                        record.payload(),
                        &mut admission.decoding(),
                    )?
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
                && let Some(label) = record_label(
                    reader,
                    record.attributes(),
                    record.payload(),
                    &mut admission.decoding(),
                )?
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
    let mut generator = LoadedGenerator::from_rows(rows, parents, edges, parent_labels, extent)?;
    if admission.is_metered()
        && let Some(r) = admission.finish(generator.resident_bytes())?
    {
        generator.set_reservation(r)?;
    }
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

fn table_row(
    reader: &LocalReader,
    record: &vtr::RecordSummary,
    formatted_log: bool,
    budget: &mut DecodeBudget,
) -> anyhow::Result<Transaction> {
    let payload = record.payload();
    let payload = if formatted_log {
        payload.field("value")?
    } else {
        payload
    };
    let attrs = record_attributes(
        reader,
        record.attributes(),
        Some(record.kind()),
        payload,
        budget,
    )?;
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

pub(super) fn load_table(
    reader: &LocalReader,
    track: TrackRef,
    budget: Option<&crate::remote::memory::MemoryBudget>,
    compact: bool,
) -> anyhow::Result<GeneratorRows> {
    let mut admission = LoadBudget::new(budget, None)?;
    let mut rows = Vec::new();
    let mut encoder = compact.then(AttributeEncoder::default);
    for block in reader.transaction_blocks(track.0) {
        let mut result = Ok(());
        block.summaries(|record| {
            let mut decode = admission.decoding();
            result = table_row(reader, &record, false, &mut decode).and_then(|mut row| {
                let count = row.attributes.len();
                if let Some(added) = encoder.as_mut().and_then(|e| e.encode(&mut rows, &mut row)) {
                    decode.finish_indexed_row(count, added)?;
                } else {
                    decode.finish_row(&row)?;
                }
                rows.push(row);
                Ok(())
            });
            result.is_ok()
        })?;
        result?;
    }
    if let Some(mut encoder) = encoder {
        encoder.flush(&mut rows);
    }
    rows.shrink_to_fit();
    let mut rows = GeneratorRows::new(track, rows)?;
    if budget.is_some() {
        rows.reserve_table(admission)?;
    }
    Ok(rows)
}

fn transaction(
    reader: &LocalReader,
    record: &vtr::Record,
    preview: Option<&GeneratorRows>,
    child_blocks: &mut Option<HashSet<u64>>,
    budget: &mut DecodeBudget,
) -> anyhow::Result<Transaction> {
    let formatted_log = record.kind() == vtr::RecordKind::Log
        && vtr::logging::metadata(reader, record.datatype())?.is_some();
    let mut transaction = match preview {
        Some(rows) => rows
            .transaction(TransactionRef(record.id()))
            .context("transaction missing from table")?
            .clone(),
        None => table_row(reader, &record.clone().into(), formatted_log, budget)?,
    };
    if formatted_log {
        let attrs = transaction.attributes_mut();
        let datatype = record.datatype();
        let declaration = reader.declarations().types.get(datatype)?;
        attrs.push(TransactionAttribute {
            key: "log.datatype".into(),
            value: AttributeValue::U64(u64::from(datatype)),
        });
        attrs.extend(attributes(reader, &declaration.attributes).into_iter().map(
            |(key, value)| TransactionAttribute {
                key: key.into(),
                value,
            },
        ));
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
    embedded_activity(reader, record, &mut transaction, budget)?;
    if record.child_blocks().is_empty() {
        sort_activity(&mut transaction);
    } else {
        let available = child_blocks.get_or_insert_with(|| {
            reader
                .sections()
                .iter()
                .map(|section| section.block_number)
                .collect()
        });
        let missing: Vec<_> = record
            .child_blocks()
            .iter()
            .filter(|number| !available.contains(number))
            .copied()
            .map(AttributeValue::U64)
            .collect();
        if !missing.is_empty() {
            transaction.attributes_mut().push(TransactionAttribute {
                key: "record.missing_child_blocks".into(),
                value: AttributeValue::List(missing),
            });
        }
    }
    Ok(transaction)
}

// VTR stores only an ID per occurrence. Preserve that sharing for heap
// strings so one large name cannot multiply by the number of stages.
fn embedded_activity(
    reader: &LocalReader,
    record: &vtr::Record,
    transaction: &mut Transaction,
    budget: &mut DecodeBudget,
) -> anyhow::Result<()> {
    const INLINE_BYTES: usize = 23; // SmolStr::new_inline capacity
    budget.reserve(
        record.events().len() * size_of::<TransactionEvent>()
            + record.stages().len() * size_of::<TransactionStage>(),
    )?;
    let mut names = HashMap::<u32, SmolStr>::new();
    let mut name = |id, budget: &mut DecodeBudget<'_>| -> anyhow::Result<SmolStr> {
        let text = reader.string(id)?;
        if text.len() <= INLINE_BYTES {
            return Ok(SmolStr::new_inline(text));
        }
        if let Some(name) = names.get(&id) {
            return Ok(name.clone());
        }
        budget.reserve(text.len() + 2 * size_of::<usize>() + 2 * size_of::<(u32, SmolStr)>())?;
        let name = SmolStr::new(text);
        names.insert(id, name.clone());
        Ok(name)
    };
    transaction.events = Vec::with_capacity(record.events().len());
    for event in record.events() {
        reserve_attributes(reader, &event.attributes, budget)?;
        transaction.events.push(TransactionEvent {
            id: TransactionRef(event.id),
            generator: None,
            time: event.time,
            name: name(event.name, budget)?,
            attributes: attributes(reader, &event.attributes),
        });
    }
    transaction.stages = Vec::with_capacity(record.stages().len());
    for stage in record.stages() {
        reserve_attributes(reader, &stage.attributes, budget)?;
        let lane = name(stage.lane, budget)?;
        transaction.stages.push(TransactionStage {
            id: TransactionRef(stage.id),
            generator: None,
            name: name(stage.name, budget)?,
            lane: if lane.is_empty() {
                DEFAULT_LANE.into()
            } else {
                lane
            },
            begin: stage.begin,
            end: stage.end,
            attributes: attributes(reader, &stage.attributes),
        });
    }
    Ok(())
}

fn add_child(
    reader: &LocalReader,
    transaction: &mut Transaction,
    located: &vtr::Record,
    admission: &mut LoadBudget,
) -> anyhow::Result<()> {
    let generator = TrackRef(located.generator().context("child has no source")?);
    let node = reader.node(vtr::NodeId(generator.0))?;
    let name = reader.string(node.name)?;
    let mut budget = admission.decoding();
    let attributes: Attributes = record_attributes(
        reader,
        located.attributes(),
        None,
        located.payload(),
        &mut budget,
    )?
    .into_iter()
    .map(|attr| (attr.key.into(), attr.value))
    .collect();
    budget.finish_child(name, &attributes)?;
    match located.kind() {
        vtr::RecordKind::Event => transaction.events.push(TransactionEvent {
            id: TransactionRef(located.id()),
            generator: Some(generator),
            time: located.begin(),
            name: name.into(),
            attributes,
        }),
        vtr::RecordKind::Stage => transaction.stages.push(TransactionStage {
            id: TransactionRef(located.id()),
            generator: Some(generator),
            name: name.into(),
            lane: DEFAULT_LANE.into(),
            begin: located.begin(),
            end: Some(located.end()),
            attributes,
        }),
        _ => anyhow::bail!("unexpected located child kind"),
    }
    Ok(())
}

fn sort_activity(transaction: &mut Transaction) {
    transaction
        .events
        .sort_unstable_by_key(|event| (event.time, event.id.0));
    transaction
        .stages
        .sort_unstable_by_key(|stage| (stage.begin, stage.id.0));
}

fn relation(reader: &LocalReader, edge: vtr::Relation) -> Relation {
    Relation {
        kind: reader.string(edge.kind).expect("relation kind").into(),
        from: TransactionRef(edge.source),
        to: TransactionRef(edge.destination),
        attributes: attributes(reader, &edge.attributes),
    }
}
