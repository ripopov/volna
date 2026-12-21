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
        (b"not a recording", "expected VTR, FST or VCD"),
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

#[test]
fn vcd_selections_survive_source_removal_and_share_alias_storage() {
    use volna_trace::data::{SignalShape, WaveValue};
    let waves = include_bytes!("../../vtr/vtr-convert/tests/fixtures/waves.vcd");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("renamed.fst");
    let compressed = [gzip(&waves[..27]), gzip(&waves[27..])].concat();
    let budget = MemoryBudget::new(1 << 20);
    for bytes in [waves.as_slice(), &compressed] {
        std::fs::write(&path, bytes).unwrap();
        for spec in [OpenSpec::Path(path.clone()), image(bytes)] {
            let session = spec.open_with(Some(&budget), |_, _| Ok(())).unwrap();
            if path.exists() {
                std::fs::remove_file(&path).unwrap();
            }
            assert_eq!(session.format(), Some("VCD"));
            assert_eq!(session.info().timescale, -8);
            assert_eq!(session.info().time_range, (0, 10));
            assert_eq!(session.info().signal_count, 4);
            let used = budget.used();
            assert_eq!(used, session.resident_bytes());
            let id = |name: &str| {
                session
                    .hierarchy()
                    .vars()
                    .find(|v| v.name == name)
                    .unwrap()
                    .signal
            };
            let clk = session.load_signal(id("clk")).unwrap();
            let alias = session.load_signal(id("alias")).unwrap();
            assert!(std::sync::Arc::ptr_eq(&clk, &alias));
            assert_eq!(clk.value(clk.index_at(6)), WaveValue::Bits("1".into()));
            let event = session.load_signal(id("pulse")).unwrap();
            assert_eq!(event.shape(), SignalShape::Event);
            assert_eq!(
                (0..event.len()).map(|i| event.time(i)).collect::<Vec<_>>(),
                [5, 5, 7]
            );
            let real = session.load_signal(id("temperature")).unwrap();
            assert_eq!(real.value(real.index_at(5)), WaveValue::Real(-2.5));
            for _ in 0..2 {
                let bus = session.load_signal(id("bus [3:0]")).unwrap();
                assert_eq!(bus.value(bus.index_at(0)), WaveValue::Bits("10xz".into()));
                assert_eq!(bus.value(bus.index_at(7)), WaveValue::Bits("z001".into()));
                assert_eq!(budget.used(), used);
            }
        }
        assert_eq!(budget.used(), 0);
    }
}

#[test]
fn vcd_dump_blocks_and_equal_time_changes_keep_file_order_across_buffers() {
    use volna_trace::data::WaveValue;
    let wide = "1".repeat(70001);
    let source = format!(
        "  $comment {} $end
        $timescale 100ps $end
        $var wire 70001 unusual-identifier bus $end
        $var string 0 ! state $end
        $enddefinitions $end
        $dumpvars bx unusual-identifier sreset ! $end
        #1 $dumpall b{wide} unusual-identifier $end
        #2 $dumpoff bx unusual-identifier $end
        #4 $dumpon bZ01 unusual-identifier srun ! $end
        #4 b10 unusual-identifier #50",
        "a ".repeat(20000)
    );
    let session = image(source.as_bytes()).open().unwrap();
    assert_eq!(session.info().timescale, -10);
    assert_eq!(session.info().time_range, (0, 50));
    let bus = session
        .load_signal(session.hierarchy().var(0).signal)
        .unwrap();
    assert_eq!(bus.value(Some(0)), WaveValue::Bits("x".repeat(70001)));
    assert_eq!(bus.value(Some(1)), WaveValue::Bits(wide));
    assert_eq!(
        bus.value(bus.index_at(3)),
        WaveValue::Bits("x".repeat(70001))
    );
    assert_eq!(
        bus.value(Some(3)),
        WaveValue::Bits("z".repeat(69999) + "01")
    );
    assert_eq!(
        bus.value(bus.index_at(4)),
        WaveValue::Bits("0".repeat(69999) + "10")
    );
    let text = session
        .load_signal(session.hierarchy().var(1).signal)
        .unwrap();
    assert_eq!(
        text.value(text.index_at(4)),
        WaveValue::Bytes(b"run".to_vec())
    );
}

#[test]
fn broken_vcd_commands_do_not_publish_partial_histories() {
    let budget = MemoryBudget::new(1 << 20);
    for body in [
        "#5 #4",
        "0?",
        "b101 !",
        "bq !",
        "r1 !",
        "$dumpvars 1!",
        "$end",
        "$dumpon $dumpoff $end $end",
        "b0",
        "#18446744073709551616",
    ] {
        let source = format!("$var wire 1 ! clk $end $enddefinitions $end 0! {body}");
        let err = image(source.as_bytes())
            .open_with(Some(&budget), |_, _| Ok(()))
            .err()
            .expect(body);
        assert!(err.to_string().contains("VCD"), "{err}");
        assert_eq!(budget.used(), 0);
    }
}

#[test]
fn cancelling_or_limiting_a_vcd_scan_releases_partial_results() {
    let source = include_bytes!("fixtures/source/picorv32.vcd");
    let budget = MemoryBudget::new(4 << 20);
    let error = image(source)
        .open_with(Some(&budget), |n, _| {
            anyhow::ensure!(n < 200_000, "cancelled");
            Ok(())
        })
        .err()
        .unwrap();
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert_eq!(budget.used(), 0);
    budget.set_object_limit(512);
    let error = image(source)
        .open_with(Some(&budget), |_, _| Ok(()))
        .err()
        .unwrap();
    assert!(error.to_string().contains("object size limit"), "{error}");
    assert_eq!(budget.used(), 0);
    let session = image(source).open().unwrap();
    let signals: Vec<_> = session.hierarchy().vars().map(|v| v.signal).collect();
    assert!(signals.len() > 400);
    for _ in 0..2 {
        assert!(
            session
                .load_signals(&signals)
                .iter()
                .all(|(_, h)| h.is_ok())
        );
    }
}

#[test]
fn delayed_signals_and_dump_gaps_show_unknowns_without_fabricating_initial_edges() {
    use volna_trace::data::WaveValue;
    let session = image(
        b"$var wire 5 # bus $end $var wire 1 ! unused $end $enddefinitions $end
        #3 b1 # #5 b10x1 # $dumpoff $end #8 $dumpon b0 # $end",
    )
    .open()
    .unwrap();
    let bus = session
        .load_signal(session.hierarchy().var(0).signal)
        .unwrap();
    assert_eq!(bus.time(0), 3);
    for (time, bits) in [(0, "xxxxx"), (4, "00001"), (6, "xxxxx"), (8, "00000")] {
        assert_eq!(bus.value(bus.index_at(time)), WaveValue::Bits(bits.into()));
    }
    let unused = session
        .load_signal(session.hierarchy().var(1).signal)
        .unwrap();
    assert!(unused.is_empty());
    assert_eq!(
        unused.value(unused.index_at(8)),
        WaveValue::Bits("x".into())
    );
}
