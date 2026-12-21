use std::io::Write;
use volna_trace::OpenSpec;
use volna_trace::data::SignalRef;
use volna_trace::remote::memory::MemoryBudget;
use volna_trace::testing::assert_value_fixture;

const VALUES: &[u8] = include_bytes!("../../vtr/vtr-convert/tests/fixtures/values.fst");
const WRAPPED: &[u8] = include_bytes!("../../vtr/vtr-convert/tests/fixtures/values-wrapped.fst");

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn image(bytes: &[u8]) -> OpenSpec {
    OpenSpec::Bytes {
        name: "recording.vtr".into(),
        bytes: bytes.to_vec(),
    }
}

#[test]
fn fst_opens_from_original_or_compressed_sources_regardless_of_name() {
    let dir = tempfile::tempdir().unwrap();
    for bytes in [VALUES, WRAPPED, &gzip(VALUES), &gzip(WRAPPED)] {
        let path = dir.path().join("recording.kanata");
        std::fs::write(&path, bytes).unwrap();
        for spec in [OpenSpec::Path(path), image(bytes)] {
            let session = spec.open().unwrap();
            assert_eq!(session.format(), Some("FST"));
            drop(assert_value_fixture(session.as_ref()));
            let id = session.hierarchy().var(2).signal;
            let ids = [id, SignalRef(u32::MAX), id];
            let loaded = session.load_signals(&ids);
            assert!(loaded.iter().map(|r| r.0).eq(ids));
            assert!(loaded[1].1.is_err());
            assert!(std::sync::Arc::ptr_eq(
                loaded[0].1.as_ref().unwrap(),
                loaded[2].1.as_ref().unwrap()
            ));
        }
    }
}

#[test]
fn browse_under_a_history_limit_then_retry_and_release_the_selection() {
    let budget = MemoryBudget::new(1 << 20);
    budget.set_object_limit(1);
    let session = image(VALUES)
        .open_with(Some(&budget), |_, _| Ok(()))
        .unwrap();
    let id = session.hierarchy().var(1).signal;
    let metadata = budget.used();
    assert!(session.load_signal(id).is_err());
    assert_eq!(metadata, budget.used());
    budget.set_object_limit(4096);
    let history = session.load_signal(id).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(metadata + history.resident_bytes(), budget.used());
    drop(history);
    assert_eq!(metadata, budget.used());
    drop(session);
    assert_eq!(budget.used(), 0);
}

#[test]
fn cancellation_and_expansion_limits_release_input_storage() {
    let budget = MemoryBudget::new(WRAPPED.len() as u64 + 1);
    assert!(
        image(WRAPPED)
            .open_with(Some(&budget), |_, _| Ok(()))
            .is_err()
    );
    assert_eq!(budget.used(), 0);
    budget.set_limit(1 << 20);
    let error = image(WRAPPED)
        .open_with(Some(&budget), |done, _| {
            anyhow::ensure!(done == 0, "cancelled");
            Ok(())
        })
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "cancelled");
    assert_eq!(budget.used(), 0);
}

#[test]
fn damaged_or_unsupported_recordings_report_the_detected_format() {
    for (bytes, message) in [
        (&VALUES[..329], "FST"),
        (&WRAPPED[..45], "FST"),
        (&gzip(VALUES)[..20], "gzip"),
        (b"Kanata\t0003", "version 0003"),
        (b"Kanata\t0004", "Kanata 0004"),
        (b"  \n$comment hello $end \n $timescale 1ns $end", "VCD"),
        (b"\xd9\xd9\xf7\x9f", "FTR"),
        (b"not a recording", "expected VTR or FST"),
        (b"", "empty"),
    ] {
        let error = image(bytes).open().err().unwrap();
        assert!(error.to_string().contains(message), "{error:#}");
    }
}

#[test]
fn vtr_header_determines_loading_independently_of_extension() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("recording.fst");
    let image = include_bytes!("fixtures/values.vtr");
    std::fs::write(&path, image).unwrap();
    for spec in [
        OpenSpec::Path(path),
        OpenSpec::Bytes {
            name: "recording.kanata".into(),
            bytes: image.to_vec(),
        },
    ] {
        let session = spec.open().unwrap();
        assert_eq!(session.format(), Some("VTR"));
        let signal = session.hierarchy().var(2).signal;
        let history = session.load_signal(signal).unwrap();
        assert_eq!(
            history.value(history.index_at(5)),
            volna_trace::data::WaveValue::Bits("01xzuwlh-".into())
        );
    }
}

#[test]
fn enum_literals_and_wide_bus_edges_survive_reselection() {
    use volna_trace::data::value_view::ValueView;
    let session = image(include_bytes!("fixtures/wide.fst")).open().unwrap();
    let hierarchy = session.hierarchy();
    let phase = hierarchy
        .vars()
        .find(|v| v.name.starts_with("phase"))
        .unwrap();
    let table = hierarchy.enum_table(phase.enum_table.unwrap()).unwrap();
    assert_eq!(
        table.entries,
        [("IDLE".into(), "00".into()), ("RUN".into(), "10".into())]
    );
    let bus = hierarchy
        .vars()
        .find(|v| v.name.starts_with("bus"))
        .unwrap();
    for _ in 0..2 {
        let history = session.load_signal(bus.signal).unwrap();
        for (t, ends) in [(0, (b'0', b'1')), (5, (b'1', b'0'))] {
            let ValueView::Logic(bits) = history.value_view(history.index_at(t)) else {
                panic!("expected logic bus");
            };
            assert_eq!(bits.width, 257);
            assert_eq!((bits.bit(0), bits.bit(256)), ends);
        }
    }
}

#[test]
fn sparse_selection_preserves_values_and_aliases_in_requested_order() {
    use volna_trace::data::WaveValue;
    let session = image(VALUES).open().unwrap();
    let hierarchy = session.hierarchy();
    let ids = [3, 0, 2].map(|i| hierarchy.var(i).signal);
    let loaded = session.load_signals(&ids);
    assert!(loaded.iter().map(|entry| entry.0).eq(ids));
    let logic = loaded[0].1.as_ref().unwrap();
    let text = loaded[1].1.as_ref().unwrap();
    assert_eq!(
        logic.value(logic.index_at(5)),
        WaveValue::Bits("01xzuwlh-".into())
    );
    assert_eq!(text.value(text.index_at(10)), WaveValue::Bytes(vec![]));
    assert!(std::sync::Arc::ptr_eq(logic, loaded[2].1.as_ref().unwrap()));
}

#[test]
fn damaged_frame_or_wrapper_releases_memory_before_reopening() {
    let budget = MemoryBudget::new(1 << 20);
    let mut frame = VALUES.to_vec();
    // The first frame declares four handles after two single-byte lengths.
    frame[330 + 1 + 4 * 8 + 2] = 3;
    let mut range = VALUES.to_vec();
    range[17..25].copy_from_slice(&19u64.to_be_bytes());
    let mut wrapper = WRAPPED.to_vec();
    wrapper[9..17].copy_from_slice(&u64::MAX.to_be_bytes());
    for damaged in [frame, range, wrapper] {
        let error = image(&damaged)
            .open_with(Some(&budget), |_, _| Ok(()))
            .err()
            .unwrap();
        assert!(error.to_string().contains("FST"), "{error:#}");
        assert_eq!(budget.used(), 0);
    }
    let session = image(VALUES)
        .open_with(Some(&budget), |_, _| Ok(()))
        .unwrap();
    drop(assert_value_fixture(session.as_ref()));
}
