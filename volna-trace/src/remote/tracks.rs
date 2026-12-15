//! Cooperative decoding of complete transaction payloads.

use super::attributes::{Values, attribute, attributes};
use super::decode::{Decoder, Reader, Step};
use super::memory::MemoryBudget;
use super::objects::{GeneratorPayload, TrackPayload};
use crate::data::loaded_tracks::LoadedTrack;
use crate::data::loaded_tracks::{LoadedRelation, TransactionLocation};
use crate::data::transactions::{
    Relation, SpanKind, Status, TrackRef, Transaction, TransactionAttribute, TransactionEvent,
    TransactionRef, TransactionStage,
};
use crate::session::Session;
use std::sync::Arc;

pub struct TrackDecoder(Decoder<LoadedTrack>);

pub enum TrackStep {
    NeedInput,
    Yield,
    Decoded(LoadedTrack),
}

impl TrackDecoder {
    pub fn new(
        declared: u64,
        limit: u64,
        budget: &MemoryBudget,
        session: Arc<dyn Session>,
    ) -> anyhow::Result<Self> {
        Ok(Self(Decoder::new(
            declared,
            limit,
            budget,
            move |reader| {
                Box::pin(async move {
                    let before = reader.charged();
                    let values = Values::read(&reader).await?;
                    let shared = Arc::new(reader.take_since(before)?);
                    let payload = payload(&reader, &values).await?;
                    let mut workspace = session
                        .tracks()
                        .len()
                        .checked_mul(128)
                        .ok_or_else(|| anyhow::anyhow!("track workspace size overflow"))?;
                    for generator in &payload.generators {
                        reader.checkpoint().await;
                        workspace = generator
                            .transactions
                            .len()
                            .checked_add(generator.relations.len())
                            .and_then(|n| n.checked_mul(128))
                            .and_then(|n| n.checked_add(workspace))
                            .ok_or_else(|| anyhow::anyhow!("track workspace size overflow"))?;
                    }
                    reader.charge(workspace)?;
                    let mut loaded = payload
                        .into_loaded(session.tracks(), || reader.checkpoint())
                        .await?;
                    for generator in &mut loaded.generators {
                        Arc::get_mut(generator)
                            .expect("unpublished generator")
                            .set_shared_reservation(Arc::clone(&shared));
                    }
                    Ok(loaded)
                })
            },
        )?))
    }
    pub fn feed(&mut self, bytes: Vec<u8>) -> anyhow::Result<()> {
        self.0.feed(bytes)
    }
    pub fn step(&mut self) -> anyhow::Result<TrackStep> {
        Ok(match self.0.step()? {
            Step::NeedInput => TrackStep::NeedInput,
            Step::Yield => TrackStep::Yield,
            Step::Ready(track, _) => TrackStep::Decoded(track),
        })
    }
}

async fn optional_track(r: &Reader) -> anyhow::Result<Option<TrackRef>> {
    Ok(if r.boolean().await? {
        Some(TrackRef(r.u32().await?))
    } else {
        None
    })
}

async fn payload(r: &Reader, values: &Values) -> anyhow::Result<TrackPayload> {
    Ok(TrackPayload {
        track: TrackRef(r.u32().await?),
        generators: r
            .vector(36, || async {
                let before = r.charged();
                let mut generator = GeneratorPayload {
                    reservation: None,
                    generator: TrackRef(r.u32().await?),
                    transactions: r.vector(55, || transaction(r, values)).await?,
                    parents: r
                        .vector(20, || async {
                            Ok((
                                TransactionRef(r.u64().await?),
                                TransactionLocation {
                                    transaction: TransactionRef(r.u64().await?),
                                    generator: optional_track(r).await?,
                                },
                            ))
                        })
                        .await?,
                    parent_labels: r
                        .vector(16, || async {
                            Ok((TransactionRef(r.u64().await?), r.string().await?))
                        })
                        .await?,
                    relations: r
                        .vector(48, || async {
                            Ok(LoadedRelation {
                                id: r.u64().await?,
                                from_generator: optional_track(r).await?,
                                to_generator: optional_track(r).await?,
                                relation: Relation {
                                    kind: r.string().await?,
                                    from: TransactionRef(r.u64().await?),
                                    to: TransactionRef(r.u64().await?),
                                    attributes: attributes(r, values, 0).await?,
                                },
                            })
                        })
                        .await?,
                };
                let index_bytes = generator
                    .transactions
                    .len()
                    .checked_mul(128)
                    .and_then(|n| {
                        generator
                            .parents
                            .len()
                            .checked_mul(64)
                            .and_then(|p| n.checked_add(p))
                    })
                    .and_then(|n| {
                        generator
                            .parent_labels
                            .len()
                            .checked_mul(64)
                            .and_then(|p| n.checked_add(p))
                    })
                    .and_then(|n| {
                        generator
                            .relations
                            .len()
                            .checked_mul(64)
                            .and_then(|p| n.checked_add(p))
                    })
                    .and_then(|n| {
                        n.checked_add(
                            std::mem::size_of::<crate::data::loaded_tracks::LoadedGenerator>()
                                + std::mem::size_of::<crate::data::loaded_tracks::GeneratorRows>()
                                + 80,
                        )
                    })
                    .ok_or_else(|| anyhow::anyhow!("track index size overflow"))?;
                r.charge(index_bytes)?;
                generator.reservation = Some(r.take_since(before)?);
                Ok(generator)
            })
            .await?,
    })
}

async fn transaction(r: &Reader, values: &Values) -> anyhow::Result<Transaction> {
    r.charge(std::mem::size_of::<Vec<TransactionAttribute>>() + 2 * std::mem::size_of::<usize>())?;
    Ok(Transaction {
        id: TransactionRef(r.u64().await?),
        generator: TrackRef(r.u32().await?),
        begin: r.u64().await?,
        end: r.u64().await?,
        status: Status::try_from(r.u8().await?)?,
        kind: SpanKind::try_from(r.u8().await?)?,
        parent: if r.boolean().await? {
            Some(TransactionRef(r.u64().await?))
        } else {
            None
        },
        attributes: r
            .vector(13, || async {
                Ok(TransactionAttribute {
                    key: r.string().await?.into(),
                    value: attribute(r, values, 0).await?,
                })
            })
            .await?
            .into(),
        events: r
            .vector(25, || async {
                // Detail IDs also occupy row indexes and endpoint-validation workspace.
                r.charge(256)?;
                Ok(TransactionEvent {
                    id: TransactionRef(r.u64().await?),
                    generator: optional_track(r).await?,
                    time: r.u64().await?,
                    name: r.string().await?.into(),
                    attributes: attributes(r, values, 0).await?,
                })
            })
            .await?,
        stages: r
            .vector(34, || async {
                r.charge(256)?;
                Ok(TransactionStage {
                    id: TransactionRef(r.u64().await?),
                    generator: optional_track(r).await?,
                    name: r.string().await?.into(),
                    lane: r.string().await?.into(),
                    begin: r.u64().await?,
                    end: if r.boolean().await? {
                        Some(r.u64().await?)
                    } else {
                        None
                    },
                    attributes: attributes(r, values, 0).await?,
                })
            })
            .await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::transactions::{AttributeValue, Track};
    use crate::remote::transport::DATA_BYTES;

    fn sample() -> TrackPayload {
        let transactions = (0..30)
            .map(|id| Transaction {
                id: TransactionRef(id),
                generator: TrackRef(1),
                begin: id,
                end: if id == 0 { 10000 } else { id },
                status: Status::try_from((id % 5) as u8).unwrap(),
                kind: SpanKind::try_from((id % 6) as u8).unwrap(),
                parent: (id > 0).then_some(TransactionRef(0)),
                attributes: (0..3)
                    .map(|index| TransactionAttribute {
                        key: format!("attribute{index}").into(),
                        value: AttributeValue::F64(f64::NAN),
                    })
                    .collect::<Vec<_>>()
                    .into(),
                events: vec![TransactionEvent {
                    id: TransactionRef(1000 + id * 2),
                    generator: (id % 2 == 0).then_some(TrackRef(2)),
                    time: id,
                    name: "event".into(),
                    attributes: vec![("bytes".into(), AttributeValue::Bytes(vec![0, 255]))],
                }],
                stages: vec![TransactionStage {
                    id: TransactionRef(1001 + id * 2),
                    generator: (id % 2 == 0).then_some(TrackRef(2)),
                    name: "stage".into(),
                    lane: "raw lane".into(),
                    begin: id,
                    end: (id % 2 == 0).then_some(id),
                    attributes: vec![(
                        "text".into(),
                        AttributeValue::Text(if id == 0 {
                            "λ𐀀".repeat(DATA_BYTES / 3)
                        } else {
                            "label".into()
                        }),
                    )],
                }],
            })
            .collect();
        TrackPayload {
            track: TrackRef(1),
            generators: vec![GeneratorPayload {
                reservation: None,
                generator: TrackRef(1),
                transactions,
                parents: (1..30)
                    .map(|id| {
                        (
                            TransactionRef(id),
                            TransactionLocation {
                                transaction: TransactionRef(0),
                                generator: Some(TrackRef(1)),
                            },
                        )
                    })
                    .collect(),
                parent_labels: vec![],
                relations: (0..2)
                    .map(|id| LoadedRelation {
                        id,
                        from_generator: Some(TrackRef(2)),
                        to_generator: Some(TrackRef(3)),
                        relation: Relation {
                            kind: "parallel".into(),
                            from: TransactionRef(1001),
                            to: TransactionRef(100),
                            attributes: vec![("real".into(), AttributeValue::F64(f64::NAN))],
                        },
                    })
                    .collect(),
            }],
        }
    }

    fn session() -> Arc<dyn Session> {
        let catalog: Vec<_> = (0..4)
            .map(|id| Track {
                id: TrackRef(id),
                path: vec![id.to_string()],
                kind: "raw".into(),
                attributes: vec![],
            })
            .collect();
        let local = crate::testing::ProceduralTrace::session(1);
        let mut metadata = crate::remote::objects::Metadata::from_session(local.as_ref());
        metadata.tracks = catalog;
        metadata.capabilities.transactions = true;
        Arc::new(crate::remote::session::RemoteSession::new(11, metadata).unwrap())
    }

    #[test]
    fn full_transaction_details_roundtrip_with_chunked_large_values() {
        let bytes = bincode::serialize(&sample()).unwrap();
        for size in [1, 7, DATA_BYTES] {
            let budget = MemoryBudget::new(8 * 1024 * 1024);
            let mut decoder =
                TrackDecoder::new(bytes.len() as u64, bytes.len() as u64, &budget, session())
                    .unwrap();
            let mut chunks = bytes.chunks(size);
            let loaded = loop {
                match decoder.step().unwrap() {
                    TrackStep::NeedInput => decoder
                        .feed(chunks.next().expect("remaining bytes").to_vec())
                        .unwrap(),
                    TrackStep::Yield => {}
                    TrackStep::Decoded(loaded) => break loaded,
                }
            };
            assert_eq!(
                bincode::serialize(&TrackPayload::from_loaded(&loaded)).unwrap(),
                bytes
            );
            assert!(chunks.next().is_none());
            assert_eq!(loaded.generators.len(), 1);
            let expected_keys: std::collections::BTreeSet<_> = sample().generators[0]
                .transactions
                .iter()
                .flat_map(|tx| tx.attributes.iter().map(|a| a.key.as_str()))
                .map(str::to_owned)
                .collect();
            assert_eq!(
                loaded.generators[0]
                    .attribute_catalogue()
                    .iter()
                    .map(|a| a.key.clone())
                    .collect::<std::collections::BTreeSet<_>>(),
                expected_keys
            );
            let mut overlap = Vec::new();
            loaded.generators[0]
                .visit_window(20, 20, |tx| {
                    overlap.push(tx.id);
                    true
                })
                .unwrap();
            assert_eq!(overlap, [TransactionRef(0), TransactionRef(20)]);
            assert_eq!(loaded.generators[0].relations().len(), 2);
            let total = budget.used();
            assert!(total > 0);
            let retained_generator = Arc::clone(&loaded.generators[0]);
            drop(loaded);
            assert_eq!(budget.used(), total);
            drop(retained_generator);
            assert_eq!(budget.used(), 0);
        }
    }

    #[test]
    fn invalid_status_truncation_and_oversized_collections_are_rejected() {
        let valid = bincode::serialize(&sample()).unwrap();
        let mut bad_status = valid.clone();
        bad_status[60] = 255;
        let mut bad_count = valid.clone();
        bad_count[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        for bytes in [bad_status, bad_count, valid[..valid.len() - 1].to_vec()] {
            let budget = MemoryBudget::new(8 * 1024 * 1024);
            let mut decoder =
                TrackDecoder::new(bytes.len() as u64, bytes.len() as u64, &budget, session())
                    .unwrap();
            let mut chunks = bytes.chunks(DATA_BYTES);
            loop {
                match decoder.step() {
                    Err(_) => break,
                    Ok(TrackStep::NeedInput) => decoder
                        .feed(chunks.next().expect("complete malformed input").to_vec())
                        .unwrap(),
                    Ok(TrackStep::Yield) => {}
                    Ok(TrackStep::Decoded(_)) => panic!("accepted invalid track"),
                }
            }
            drop(decoder);
            assert_eq!(budget.used(), 0);
        }
    }

    #[test]
    fn activity_sources_and_relation_locations_are_validated() {
        let mut unknown = sample();
        unknown.generators[0].transactions[0].events[0].generator = Some(TrackRef(99));
        let mut misplaced = sample();
        misplaced.generators[0].relations[0].from_generator = Some(TrackRef(1));
        let mut orphan_label = sample();
        orphan_label.generators[0].parent_labels =
            vec![(TransactionRef(99), "missing parent".into())];
        for payload in [unknown, misplaced, orphan_label] {
            let bytes = bincode::serialize(&payload).unwrap();
            let budget = MemoryBudget::new(8 * 1024 * 1024);
            let mut decoder =
                TrackDecoder::new(bytes.len() as u64, bytes.len() as u64, &budget, session())
                    .unwrap();
            let mut chunks = bytes.chunks(DATA_BYTES);
            loop {
                match decoder.step() {
                    Err(_) => break,
                    Ok(TrackStep::NeedInput) => {
                        decoder.feed(chunks.next().unwrap().to_vec()).unwrap();
                    }
                    Ok(TrackStep::Yield) => {}
                    Ok(TrackStep::Decoded(_)) => panic!("accepted misplaced activity"),
                }
            }
            drop(decoder);
            assert_eq!(budget.used(), 0);
        }
    }
}
