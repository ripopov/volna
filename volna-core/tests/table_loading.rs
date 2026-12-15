//! Overlapping Table and Pipeline loads for the same generator.

use volna_core::{
    App, Command,
    panels::{PanelId, PanelsCommand},
    pipeline::Rows,
    table::{TableCommand, TableState},
    testing::{a, complete_pending},
    trace::Traced,
    transaction::{TransactionCommand, TxPanelState},
    wave::viewport::Viewport,
    workspace::Workspace,
};
use volna_trace::{
    data::{Member, transactions::TrackRef},
    remote::memory::MemoryBudget,
    session::OpenSpec,
};
use vtr::{Recorder, SourceOptions, Status, Writer};

fn trace_with_activity() -> (App, Traced<TrackRef>, MemoryBudget) {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<()>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let lane = writer.intern("lane").unwrap();
    let stage = writer.intern("run").unwrap();
    let tx = writer.begin_at(work, 0, &(), None).unwrap();
    for time in 0..1024 {
        writer
            .embedded_stage(tx.owner(), time, stage, lane, Some(time + 1), vec![])
            .unwrap();
    }
    writer.end_at(tx, 1024, Status::Ok).unwrap();
    writer.close().unwrap();

    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    let track = a(TrackRef(work.id()));
    let budget = app
        .doc
        .session(track.trace)
        .unwrap()
        .memory_budget()
        .unwrap();
    (app, track, budget)
}

#[test]
fn retry_after_closing_a_failed_pipeline_only_needs_room_for_the_table() {
    let (mut app, track, budget) = trace_with_activity();
    app.handle(Command::OpenTable {
        selected: vec![a(Member::Generator(0))],
        clicked: None,
    });
    let table = app.panels.focused_id();
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    budget.set_object_limit(64 * 1024);
    complete_pending(&mut app);
    let rows = app.panels.pipeline(pipeline).unwrap().rows(&app.doc);
    assert!(matches!(rows, Rows::Failed(message) if message.contains("object size limit")));
    app.handle(Command::Panels(PanelsCommand::Close(pipeline)));
    app.handle(Command::Table(table, TableCommand::Retry));
    complete_pending(&mut app);
    let model = app.panels.get(table).unwrap().kind.table().unwrap();
    assert!(
        matches!(model.state, TableState::Ready),
        "{:?}",
        model.state
    );
    assert_eq!(model.len(), 1);
}

#[test]
fn closing_a_loading_panel_leaves_late_result_cleanup_to_the_background_executor() {
    let (mut app, track, budget) = trace_with_activity();
    let (send, background) = std::sync::mpsc::channel();
    // Only pause work from this test. The host executor is process-wide.
    let ui = std::thread::current().id();
    volna_core::background::set_executor(move |work| {
        if std::thread::current().id() == ui {
            send.send(work).unwrap();
        } else {
            std::thread::spawn(work);
        }
    });
    for command in [
        Command::OpenTable {
            selected: vec![a(Member::Generator(0))],
            clicked: None,
        },
        Command::OpenPipeline { track },
    ] {
        app.handle(command);
        let panel = app.panels.focused_id();
        let pending = app.take_requests();
        app.handle(Command::Panels(PanelsCommand::Close(panel)));
        let baseline = budget.used();
        for request in pending {
            app.deliver(request.perform());
        }
        assert!(app.panels.get(panel).is_none());
        assert!(
            budget.used() > baseline,
            "the UI thread freed the late result"
        );
        for work in background.try_iter() {
            work();
        }
        assert_eq!(budget.used(), baseline);
    }
}

#[test]
fn merged_pipeline_can_retry_all_sources_after_running_out_of_memory() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let mut tracks = Vec::new();
    for index in 0..5 {
        let name = format!("worker{index}");
        let work = writer
            .transactions::<()>(SourceOptions::new(&name, None), "WORK")
            .unwrap();
        let tx = writer.begin_at(work, 0, &(), None).unwrap();
        writer.end_at(tx, 10, Status::Ok).unwrap();
        tracks.push(a(TrackRef(work.id())));
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    let budget = app
        .doc
        .session(tracks[0].trace)
        .unwrap()
        .memory_budget()
        .unwrap();
    let limit = budget.limit();
    budget.set_limit(budget.used());
    app.handle(Command::OpenMergedPipeline { tracks });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    assert!(
        matches!(app.panels.pipeline(panel).unwrap().rows(&app.doc), Rows::Failed(message) if message.contains("memory budget"))
    );
    budget.set_limit(limit);
    app.panels.pipeline_mut(panel).unwrap().retry(&mut app.doc);
    complete_pending(&mut app);
    assert_eq!(app.panels.pipeline(panel).unwrap().row_count(&app.doc), 5);
}

#[test]
fn hiding_a_source_during_preparation_keeps_only_the_visible_rows() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let mut tracks = Vec::new();
    for name in ["fetch", "issue"] {
        let work = writer
            .transactions::<()>(SourceOptions::new(name, None), "WORK")
            .unwrap();
        for time in 0..10_000 {
            let tx = writer.begin_at(work, time, &(), None).unwrap();
            writer.end_at(tx, time + 1, Status::Ok).unwrap();
        }
        tracks.push(a(TrackRef(work.id())));
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    app.handle(Command::OpenMergedPipeline { tracks });
    let panel = app.panels.focused_id();
    for request in app.take_requests() {
        app.deliver(request.perform());
    }
    let pending = app.take_requests();
    app.panels
        .pipeline_mut(panel)
        .unwrap()
        .source_command(
            &mut app.doc,
            volna_core::pipeline::PipelineSourceCommand::SetVisible(0, false),
        )
        .unwrap();
    for request in pending {
        app.deliver(request.perform());
    }
    complete_pending(&mut app);
    let Rows::Ready(rows) = app.panels.pipeline(panel).unwrap().rows(&app.doc) else {
        panic!("visible instructions missing")
    };
    assert_eq!(rows.len(), 10_000);
    assert_eq!(rows.get(0).unwrap().0, 1);
    assert_eq!(rows.get(9_999).unwrap().1.begin, 9_999);
}

fn long_recording() -> (App, Traced<TrackRef>) {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<()>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let lane = writer.intern("lane").unwrap();
    let stage = writer.intern("run").unwrap();
    let key = writer.intern("ticket").unwrap();
    let label = writer.intern("vtr.label").unwrap();
    let edge = writer.intern("feeds").unwrap();
    let data = writer.intern("data").unwrap();
    let mut previous = None;
    for index in 0..100 {
        let start = 10 * index;
        let tx = writer.begin_at(work, start, &(), None).unwrap();
        writer
            .attribute(tx.owner(), data, vtr::Value::Bytes(vec![0; 4096]))
            .unwrap();
        if let Some(id) = previous {
            writer.relate(edge, id, tx.id(), vec![]).unwrap();
        }
        previous = Some(tx.id());
        writer
            .attribute(tx.owner(), key, vtr::Value::U64(index))
            .unwrap();
        writer
            .attribute(tx.owner(), label, vtr::Value::Text("dispatch".into()))
            .unwrap();
        writer
            .embedded_stage(tx.owner(), start + 1, stage, lane, Some(start + 4), vec![])
            .unwrap();
        writer.end_at(tx, start + 5, Status::Ok).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    let track = a(TrackRef(work.id()));
    app.doc
        .session(track.trace)
        .unwrap()
        .memory_budget()
        .unwrap()
        .set_object_limit(128 * 1024);
    (app, track)
}

fn add_instruction_lane(app: &mut App, track: Traced<TrackRef>) {
    app.handle(Command::AddToWaves(vec![a(Member::Generator(0))]));
    complete_pending(app);
    let panel = app.panels.waves_for_track(track).unwrap();
    let lane = app
        .panels
        .waves(panel)
        .unwrap()
        .items()
        .iter()
        .find_map(|entry| entry.lane())
        .unwrap();
    let generator = lane.generator(&app.doc).expect("instruction lane loaded");
    assert_eq!(generator.transactions().len(), 100);
    let Some(volna_core::analysis::AnalysisLoad::Ready(index)) = app.doc.transaction_index(track)
    else {
        panic!("missing waveform navigation")
    };
    assert_eq!(index.next_boundary(709), Some(710));
    assert_eq!(index.active_count(712), 1);
    assert_eq!(index.active_count(716), 0);
}

#[test]
fn opening_a_pipeline_from_a_large_wave_lane_preserves_instruction_stages() {
    let (mut app, track) = long_recording();
    add_instruction_lane(&mut app, track);
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    let Rows::Ready(rows) = app.panels.pipeline(pipeline).unwrap().rows(&app.doc) else {
        panic!("missing pipeline after lane failure")
    };
    assert_eq!(rows.len(), 100);
    let instruction = rows.get(71).unwrap().1;
    assert_eq!(
        volna_core::pipeline::PipelineModel::label(&instruction),
        "dispatch"
    );
    assert_eq!(instruction.stages[0].begin, 711);
}

#[test]
fn cursor_and_inspector_keep_working_after_adding_a_large_wave_lane() {
    let (mut app, track) = long_recording();
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    let inspector = app.panels.first_free_transaction().unwrap();
    let select = |app: &mut App, ordinal| {
        let (_, id) = app
            .panels
            .pipeline(pipeline)
            .unwrap()
            .row_transaction(&app.doc, ordinal)
            .unwrap();
        app.handle(Command::SelectTransaction {
            panel: pipeline,
            track,
            id,
            cursor: Some(ordinal as u64 * 10 + 2),
        });
        complete_pending(app);
        let volna_core::transaction::TxPanelState::Ready(view) =
            app.panels.transaction(inspector).unwrap().state(&app.doc)
        else {
            panic!("missing instruction")
        };
        assert_eq!(view.identity.ordinal, ordinal);
    };
    select(&mut app, 71);
    app.handle(Command::Panels(PanelsCommand::ToggleBottomDock));
    complete_pending(&mut app);
    let records = app
        .cursor_records_panel()
        .ready()
        .expect("instruction at cursor");
    assert_eq!(records.page(0..1)[0].begin, 710);
    add_instruction_lane(&mut app, track);
    select(&mut app, 72);
    assert_eq!(
        app.cursor_records_panel().ready().unwrap().page(0..1)[0].begin,
        720
    );
}

#[test]
fn inspecting_a_long_recording_preserves_the_pipeline_and_shows_owner_details() {
    let (mut app, track) = long_recording();
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    let Rows::Ready(rows) = app.panels.pipeline(pipeline).unwrap().rows(&app.doc) else {
        panic!("missing pipeline")
    };
    let (_, tx) = rows.get(71).unwrap();
    assert_eq!(volna_core::pipeline::PipelineModel::label(&tx), "dispatch");
    assert_eq!((tx.stages[0].begin, tx.stages[0].end), (711, Some(714)));
    let id = tx.id;
    app.handle(Command::SelectTransaction {
        panel: pipeline,
        track,
        id,
        cursor: None,
    });
    app.handle(Command::ShowTransaction { from: pipeline });
    complete_pending(&mut app);
    let inspector = app.panels.focused_id();
    let TxPanelState::Ready(view) = app.panels.transaction(inspector).unwrap().state(&app.doc)
    else {
        panic!("missing details")
    };
    assert_eq!(view.identity.label.as_deref(), Some("dispatch"));
    assert_eq!(view.timing.begin, 710);
    assert_eq!(view.identity.ordinal, 71);
    assert_eq!(view.lifeline[0].cells[0].name, "run");
    assert!(
        view.attributes
            .rows
            .iter()
            .any(|a| a.key == "attributes.ticket")
    );
    let next = view
        .related
        .rows
        .iter()
        .find(|r| {
            matches!(
                r.role,
                volna_core::transaction::RefRole::Relation { outgoing: true }
            )
        })
        .unwrap();
    assert_eq!(next.label.as_deref(), Some("dispatch"));
    app.handle(Command::Transaction(
        inspector,
        volna_core::transaction::TransactionCommand::Jump {
            track: next.target_track().unwrap(),
            id: next.target.transaction,
        },
    ));
    complete_pending(&mut app);
    let TxPanelState::Ready(next) = app.panels.transaction(inspector).unwrap().state(&app.doc)
    else {
        panic!("missing next instruction")
    };
    assert_eq!(next.identity.ordinal, 72);
    assert_eq!(next.timing.begin, 720);
    app.handle(Command::Panels(PanelsCommand::Close(inspector)));
    complete_pending(&mut app);
    assert_eq!(
        app.panels.pipeline(pipeline).unwrap().row_count(&app.doc),
        100
    );
}

#[test]
fn oversized_child_details_leave_stage_timing_and_other_instructions_available() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<()>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let resource = writer
        .stages::<String>(SourceOptions::new("execute", None))
        .unwrap();
    for index in 0..100 {
        let start = 10 * index;
        let tx = writer.begin_at(work, start, &(), None).unwrap();
        let payload = if index == 0 {
            "x".repeat(256 * 1024)
        } else {
            String::new()
        };
        let stage = writer
            .begin_stage_at(resource, tx.owner(), start + 1, &payload)
            .unwrap();
        writer.end_stage_at(stage, start + 3).unwrap();
        writer.end_at(tx, start + 5, Status::Ok).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    let track = a(TrackRef(work.id()));
    app.doc
        .session(track.trace)
        .unwrap()
        .memory_budget()
        .unwrap()
        .set_object_limit(128 * 1024);
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    let inspector = app.panels.first_free_transaction().unwrap();
    for index in 0..2 {
        let Rows::Ready(rows) = app.panels.pipeline(pipeline).unwrap().rows(&app.doc) else {
            panic!("missing timing")
        };
        let row = rows.get(index).unwrap().1;
        assert_eq!(row.stages[0].begin, 10 * index as u64 + 1);
        let id = row.id;
        app.handle(Command::SelectTransaction {
            panel: pipeline,
            track,
            id,
            cursor: None,
        });
        complete_pending(&mut app);
        let state = app.panels.transaction(inspector).unwrap().state(&app.doc);
        if index == 0 {
            assert!(
                matches!(state, TxPanelState::Failed(message) if message.contains("object size limit"))
            );
        } else {
            assert!(matches!(state, TxPanelState::Ready(view) if view.timing.begin == 10));
        }
    }
}

fn pinned_instruction() -> (App, PanelId, PanelId) {
    let (mut app, track) = long_recording();
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    let (_, id) = app
        .panels
        .pipeline(pipeline)
        .unwrap()
        .row_transaction(&app.doc, 7)
        .unwrap();
    app.handle(Command::SelectTransaction {
        panel: pipeline,
        track,
        id,
        cursor: Some(72),
    });
    app.handle(Command::ShowTransaction { from: pipeline });
    let pin = app.panels.focused_id();
    app.handle(Command::Transaction(pin, TransactionCommand::Pin(true)));
    complete_pending(&mut app);
    check_instruction(&app, pin);
    (app, pipeline, pin)
}

fn check_instruction(app: &App, inspector: PanelId) {
    let TxPanelState::Ready(view) = app.panels.transaction(inspector).unwrap().state(&app.doc)
    else {
        panic!("instruction unavailable")
    };
    assert_eq!(view.identity.ordinal, 7);
    assert_eq!(view.timing.begin, 70);
    assert_eq!(view.lifeline[0].cells[0].name, "run");
}

fn reopen(app: &App) -> App {
    let saved = Workspace::capture(app, volna_core::testing::paths("trace.vtr"), None).unwrap();
    let mut restored = App::new();
    restored.set_session(
        app.doc
            .session(volna_core::trace::TraceId::A)
            .unwrap()
            .clone(),
    );
    saved
        .prepare(
            &restored,
            "file:///tmp/trace.vtr",
            "file:///tmp/trace.vtr.volna.json",
        )
        .unwrap()
        .commit(&mut restored)
        .unwrap();
    complete_pending(&mut restored);
    restored
}

#[test]
fn a_pinned_instruction_reopens_under_the_same_limit_without_a_pipeline() {
    let (mut app, _, pin) = pinned_instruction();
    app.handle(Command::Panels(PanelsCommand::CloseOthers(pin)));
    check_instruction(&reopen(&app), pin);
}

#[test]
fn the_remaining_inspector_keeps_its_record_when_other_readers_close() {
    for close_pin_first in [true, false] {
        let (original, pipeline, pin) = pinned_instruction();
        let mut app = reopen(&original);
        check_instruction(&app, pin);
        let (track, id) = app
            .panels
            .pipeline(pipeline)
            .unwrap()
            .row_transaction(&app.doc, 7)
            .unwrap();
        app.handle(Command::SelectTransaction {
            panel: pipeline,
            track,
            id,
            cursor: Some(72),
        });
        app.handle(Command::ShowTransaction { from: pipeline });
        let second = app.panels.focused_id();
        assert_ne!(second, pin);
        complete_pending(&mut app);
        check_instruction(&app, second);
        let order = if close_pin_first {
            [pin, pipeline]
        } else {
            [pipeline, pin]
        };
        for panel in order {
            app.handle(Command::Panels(PanelsCommand::Close(panel)));
            complete_pending(&mut app);
            check_instruction(&app, second);
        }
    }
}

#[test]
fn show_in_waves_reveals_the_pin_after_loading_unless_the_user_has_panned() {
    for pan in [false, true] {
        let (mut app, pipeline, pin) = pinned_instruction();
        let (track, id) = app
            .panels
            .pipeline(pipeline)
            .unwrap()
            .row_transaction(&app.doc, 90)
            .unwrap();
        app.doc
            .session(track.trace)
            .unwrap()
            .memory_budget()
            .unwrap()
            .set_object_limit(8 << 20);
        app.handle(Command::SelectTransaction {
            panel: pipeline,
            track,
            id,
            cursor: Some(902),
        });
        complete_pending(&mut app);
        app.doc.shared.viewport.set(Viewport {
            start: 880.,
            end: 930.,
        });
        app.handle(Command::RevealWaveTransaction { panel: pin });
        let waves = app.panels.focused_id();
        assert!(app.panels.waves(waves).is_some());
        let newer = Viewport {
            start: 480.,
            end: 530.,
        };
        if pan {
            app.doc.shared.viewport.set(newer);
        }
        complete_pending(&mut app);
        let viewport = app.doc.shared.viewport.target();
        if pan {
            assert_eq!(viewport, newer);
        } else {
            assert!(viewport.start <= 70. && viewport.end >= 75., "{viewport:?}");
        }
    }
}

fn payload_table<T: vtr::Payload + 'static>(
    payloads: &[T],
    object_limit: u64,
) -> (TableState, u64) {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<T>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    for (index, payload) in payloads.iter().enumerate() {
        let start = 10 * index as u64;
        let tx = writer.begin_at(work, start, payload, None).unwrap();
        writer.end_at(tx, start + 5, Status::Ok).unwrap();
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    app.doc
        .session(volna_core::trace::TraceId::A)
        .unwrap()
        .memory_budget()
        .unwrap()
        .set_object_limit(object_limit);
    app.handle(Command::OpenTable {
        selected: vec![a(Member::Generator(0))],
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    (table.state.clone(), table.len())
}

#[test]
fn the_table_reports_its_object_limit_before_expanding_a_large_nested_payload() {
    let groups = vec![vec![0u8; 512]; 4096];
    let (state, _) = payload_table(&[groups], 128 * 1024);
    assert!(
        matches!(&state, TableState::Failed(message) if message.contains("object size limit")),
        "{state:?}"
    );
}

#[test]
fn payloads_that_fit_together_can_be_opened_in_one_table() {
    let payloads = vec!["x".repeat(32 * 1024); 4];
    assert_eq!(payload_table(&payloads, 144 * 1024), (TableState::Ready, 4));
}

#[test]
fn removing_a_loading_source_preserves_the_other_instructions_and_shared_resource_stages() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let sources = ["first", "middle", "last"].map(|name| {
        writer
            .transactions::<()>(SourceOptions::new(name, None), "WORK")
            .unwrap()
    });
    let resource = writer
        .stages::<()>(SourceOptions::new("execute", None))
        .unwrap();
    let label = writer.intern("vtr.label").unwrap();
    let lane = writer.intern("lane").unwrap();
    let fetch = writer.intern("fetch").unwrap();
    for cycle in 0..100 {
        for (index, source) in sources.iter().enumerate() {
            let time = cycle * 30 + index as u64 * 10;
            let tx = writer.begin_at(*source, time, &(), None).unwrap();
            writer
                .attribute(
                    tx.owner(),
                    label,
                    vtr::Value::Text(format!("instruction {time}")),
                )
                .unwrap();
            writer
                .embedded_stage(tx.owner(), time, fetch, lane, Some(time + 2), vec![])
                .unwrap();
            let stage = writer
                .begin_stage_at(resource, tx.owner(), time + 3, &())
                .unwrap();
            writer.end_stage_at(stage, time + 6).unwrap();
            writer.end_at(tx, time + 7, Status::Ok).unwrap();
        }
        writer.flush().unwrap();
    }
    writer.close().unwrap();

    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    let tracks = sources.map(|s| a(TrackRef(s.id())));
    app.handle(Command::OpenMergedPipeline {
        tracks: tracks.to_vec(),
    });
    let panel = app.panels.focused_id();
    let pending = app.take_requests();
    assert!(
        app.panels
            .pipeline_mut(panel)
            .unwrap()
            .remove_source(&mut app.doc, 1)
    );
    for request in pending {
        app.deliver(request.perform());
    }
    complete_pending(&mut app);
    let model = app.panels.pipeline(panel).unwrap();
    let Rows::Ready(rows) = model.rows(&app.doc) else {
        panic!("remaining instructions missing")
    };
    assert_eq!(rows.len(), 200);
    for (index, source, time) in [
        (0, tracks[0], 0),
        (1, tracks[2], 20),
        (198, tracks[0], 2970),
        (199, tracks[2], 2990),
    ] {
        let row = rows.get(index).unwrap().1;
        assert_eq!(row.generator, source.item);
        assert_eq!(
            volna_core::pipeline::PipelineModel::label(&row),
            format!("instruction {time}")
        );
        let [fetch, execute] = row.stages.as_slice() else {
            panic!("expected both instruction stages")
        };
        assert_eq!(
            (fetch.name.as_str(), fetch.begin, fetch.end),
            ("fetch", time, Some(time + 2))
        );
        assert_eq!(
            (execute.name.as_str(), execute.begin, execute.end),
            ("execute", time + 3, Some(time + 6))
        );
    }
}

#[test]
fn a_large_source_exceeding_its_object_limit_does_not_block_another_pipeline() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let [small, large] = ["small", "large"].map(|name| {
        writer
            .transactions::<()>(SourceOptions::new(name, None), "WORK")
            .unwrap()
    });
    let label = writer.intern("vtr.label").unwrap();
    for time in 0..100 {
        for source in [small, large] {
            let tx = writer.begin_at(source, time, &(), None).unwrap();
            if source.id() == large.id() && time == 0 {
                writer
                    .attribute(tx.owner(), label, vtr::Value::Text("x".repeat(256 * 1024)))
                    .unwrap();
            }
            writer.end_at(tx, time + 1, Status::Ok).unwrap();
        }
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    let [small, large] = [small, large].map(|s| a(TrackRef(s.id())));
    let budget = app
        .doc
        .session(small.trace)
        .unwrap()
        .memory_budget()
        .unwrap();
    budget.set_object_limit(128 * 1024);
    app.handle(Command::OpenPipeline { track: large });
    let blocked = app.panels.focused_id();
    app.handle(Command::OpenPipeline { track: small });
    let ready = app.panels.focused_id();
    complete_pending(&mut app);
    assert!(
        matches!(app.panels.pipeline(blocked).unwrap().rows(&app.doc), Rows::Failed(message) if message.contains("object size limit"))
    );
    assert_eq!(app.panels.pipeline(ready).unwrap().row_count(&app.doc), 100);
    budget.set_object_limit(2 << 20);
    app.panels
        .pipeline_mut(blocked)
        .unwrap()
        .retry(&mut app.doc);
    complete_pending(&mut app);
    for panel in [ready, blocked] {
        assert_eq!(app.panels.pipeline(panel).unwrap().row_count(&app.doc), 100);
    }
}

#[test]
fn repeated_instruction_fields_fit_without_losing_distinct_values() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<u64>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let label = writer.intern("vtr.label").unwrap();
    let add = writer.intern("add").unwrap();
    let sub = writer.intern("sub").unwrap();
    for i in 0..30_000 {
        let tx = writer.begin_at(work, i, &(i + 123), None).unwrap();
        writer
            .attribute(
                tx.owner(),
                label,
                vtr::Value::Str(if i % 2 == 0 { add } else { sub }),
            )
            .unwrap();
        writer.end_at(tx, i + 1, Status::Ok).unwrap();
        if i % 300 == 299 {
            writer.flush().unwrap();
        }
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    app.doc
        .session(volna_core::trace::TraceId::A)
        .unwrap()
        .memory_budget()
        .unwrap()
        .set_object_limit(9 << 20);
    app.handle(Command::OpenTable {
        selected: vec![a(Member::Generator(0))],
        clicked: None,
    });
    complete_pending(&mut app);
    let panel = app.panels.focused_id();
    let payload = volna_core::table::columns::TransactionColumn::Attribute("payload".into());
    app.handle(Command::Table(
        panel,
        TableCommand::ShowTransactionColumn(payload.clone()),
    ));
    let model = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(
        matches!(model.state, TableState::Ready),
        "{:?}",
        model.state
    );
    assert_eq!(model.len(), 30_000);
    let column = (0..model.columns.len())
        .find(|&index| model.transaction_column(index) == Some(&payload))
        .unwrap();
    for (i, label, value) in [
        (0, "add", "0x7b"),
        (23_001, "sub", "0x5a54"),
        (29_999, "sub", "0x75aa"),
    ] {
        assert_eq!(model.cell_text(i, 0, 40).as_deref(), Some(label));
        assert_eq!(model.cell_text(i, column, 40).as_deref(), Some(value));
    }
}
