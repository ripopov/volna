//! Overlapping Table and Pipeline loads for the same generator.

use volna_core::{
    App, Command,
    panels::PanelsCommand,
    pipeline::Rows,
    table::{TableCommand, TableState},
    testing::{a, complete_pending},
    trace::Traced,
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
