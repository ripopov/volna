//! Navigation and resource limits while a large pipeline is prepared in the background.

use volna_core::{
    App, Command, Theme,
    geometry::Rect,
    panels::{PanelId, PanelsCommand},
    pipeline::{FollowActivity, RowOrderCommand, RowOrderMode, RowView, StageVisibilityCommand},
    scene::MonoMeasure,
    testing::{a, complete_pending},
    trace::Traced,
    transaction::TransactionCommand,
    wave::viewport::Viewport,
};
use volna_trace::{OpenSpec, data::transactions::TrackRef, remote::memory::MemoryBudget};
use vtr::{Recorder, SourceOptions, Status, Writer};

fn recording() -> (App, Traced<TrackRef>, MemoryBudget, u64) {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<()>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let fetch = writer.intern("fetch").unwrap();
    let run = writer.intern("run").unwrap();
    let mut last_run = 0;
    for i in 0..20_000 {
        let start = 10 * i;
        let tx = writer.begin_at(work, start, &(), None).unwrap();
        writer
            .embedded_stage(tx.owner(), start, fetch, 0, Some(start + 1), vec![])
            .unwrap();
        last_run = writer
            .embedded_stage(tx.owner(), start + 1, run, 0, Some(start + 5), vec![])
            .unwrap();
        writer.end_at(tx, start + 5, Status::Ok).unwrap();
        if i % 200 == 199 {
            writer.flush().unwrap();
        }
    }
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
    (app, track, budget, last_run)
}

fn frame(app: &mut App, panel: PanelId) {
    let theme = Theme::one_dark();
    let bounds = Rect::from_xywh(0., 0., 1280., 720.);
    app.layout_panel(panel, bounds, &theme, 1., &mut MonoMeasure);
    if let Some(command) = app.panel_measurement(panel) {
        app.handle(command);
        app.layout_panel(panel, bounds, &theme, 1., &mut MonoMeasure);
    }
    app.render_panel(panel, &theme, &mut MonoMeasure);
}

#[test]
fn jumping_to_the_last_repeated_stage_selects_its_own_instruction() {
    let (mut app, track, _, last_run) = recording();
    app.handle(Command::OpenPipeline { track });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let volna_core::pipeline::Rows::Ready(rows) =
        app.panels.pipeline(panel).unwrap().rows(&app.doc)
    else {
        panic!("pipeline failed to load")
    };
    let id = volna_trace::data::transactions::TransactionRef(last_run);
    let row = rows.row_of(track.trace, track.item, id).unwrap();
    assert_eq!(row, 19_999);
    let (_, tx) = rows.get(row).unwrap();
    let run = tx.stages.iter().find(|stage| stage.id == id).unwrap();
    assert_eq!(run.name, "run");
    assert_eq!((run.begin, run.end), (199_991, Some(199_995)));
}

#[test]
fn pipeline_that_fits_the_object_limit_can_use_temporary_workspace() {
    let (mut app, track, budget, _) = recording();
    budget.set_object_limit(5 << 20);
    app.handle(Command::OpenPipeline { track });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    assert_eq!(
        app.panels.pipeline(panel).unwrap().row_count(&app.doc),
        20_000
    );
}

#[test]
fn closing_and_reopening_a_pipeline_leaves_the_budget_for_the_new_panel() {
    let (mut app, track, budget, _) = recording();
    app.handle(Command::OpenPipeline { track });
    let old = app.panels.focused_id();
    let dispatched = app.take_requests();
    app.handle(Command::Panels(PanelsCommand::Close(old)));
    app.handle(Command::OpenPipeline { track });
    let reopened = app.panels.focused_id();
    let baseline = budget.used();
    let stale: Vec<_> = dispatched
        .into_iter()
        .map(volna_core::LoadRequest::perform)
        .collect();
    assert_eq!(
        budget.used(),
        baseline,
        "closed pipeline retained decoded data"
    );
    complete_pending(&mut app);
    for result in stale {
        app.deliver(result);
    }
    complete_pending(&mut app);
    assert_eq!(
        app.panels.pipeline(reopened).unwrap().row_count(&app.doc),
        20_000
    );
}

#[test]
fn filtered_overview_recovers_when_either_memory_limit_is_raised() {
    let (mut app, track, budget, _) = recording();
    app.handle(Command::OpenPipeline { track });
    let panel = app.panels.focused_id();
    app.panels.pipeline_mut(panel).unwrap().occupancy.visible = false;
    complete_pending(&mut app);
    frame(&mut app, panel);
    let model = app.panels.pipeline_mut(panel).unwrap();
    model.follow = FollowActivity::Off;
    model.rows.set(RowView {
        top: 0.,
        row_px: 0.03,
    });
    let limit = budget.limit();
    let object_limit = budget.object_limit();
    for per_object in [true, false] {
        let baseline = budget.used();
        if per_object {
            budget.set_object_limit(1);
        } else {
            budget.set_limit(baseline);
        }
        app.handle(Command::PipelineStageVisibility(
            panel,
            StageVisibilityCommand::Toggle("fetch".into()),
        ));
        complete_pending(&mut app);
        frame(&mut app, panel);
        assert!(
            app.panels
                .pipeline(panel)
                .unwrap()
                .last_layout()
                .is_overview()
        );
        let constrained = budget.used();
        budget.set_limit(limit);
        budget.set_object_limit(object_limit);
        complete_pending(&mut app);
        frame(&mut app, panel);
        assert!(
            budget.used() > constrained,
            "no memory reserved for the filtered overview"
        );
        assert_eq!(
            app.panels.pipeline(panel).unwrap().row_count(&app.doc),
            20_000
        );
        let recovered = budget.used();
        app.handle(Command::PipelineStageVisibility(
            panel,
            StageVisibilityCommand::ShowAll,
        ));
        complete_pending(&mut app);
        assert!(budget.used() < recovered);
    }
}

#[test]
fn show_in_pipeline_reveals_the_pin_after_sorting_unless_the_user_has_panned() {
    let (mut app, track, _, _) = recording();
    app.handle(Command::OpenPipeline { track });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let select = |app: &mut App, row| {
        let (_, id) = app
            .panels
            .pipeline(panel)
            .unwrap()
            .row_transaction(&app.doc, row)
            .unwrap();
        app.handle(Command::SelectTransaction {
            panel,
            track,
            id,
            cursor: None,
        });
        complete_pending(app);
    };
    select(&mut app, 7);
    app.handle(Command::ShowTransaction { from: panel });
    let pin = app.panels.focused_id();
    app.handle(Command::Transaction(pin, TransactionCommand::Pin(true)));
    select(&mut app, 19_000);

    for (mode, pan) in [
        (RowOrderMode::End, true),
        (
            RowOrderMode::FromStage {
                stage: "run".into(),
            },
            false,
        ),
    ] {
        let model = app.panels.pipeline_mut(panel).unwrap();
        model.follow = FollowActivity::Off;
        model.rows.set(RowView {
            top: 18_995.,
            row_px: 20.,
        });
        app.doc.shared.viewport.set(Viewport {
            start: 189_990.,
            end: 190_020.,
        });
        frame(&mut app, panel);
        app.handle(Command::PipelineOrder(
            panel,
            RowOrderCommand::SetMode(mode),
        ));
        let dispatched = app.take_requests();
        app.handle(Command::RevealTransaction { panel: pin });
        let newer = Viewport {
            start: 480.,
            end: 530.,
        };
        if pan {
            app.doc.shared.viewport.set(newer);
        }
        for request in dispatched {
            app.deliver(request.perform());
        }
        complete_pending(&mut app);
        frame(&mut app, panel);
        let viewport = app.doc.shared.viewport.target();
        let model = app.panels.pipeline(panel).unwrap();
        assert_eq!(model.selected_row(&app.doc), Some(19_000));
        if pan {
            assert_eq!(viewport, newer);
        } else {
            assert!(viewport.start <= 70. && viewport.end >= 75., "{viewport:?}");
            assert!(model.last_layout().row_range.contains(&7));
        }
    }
}

#[test]
fn resource_stage_jump_crosses_a_long_gap_and_disambiguates_simultaneous_owners() {
    use volna_trace::data::transactions::TransactionRef;
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let jobs = writer
        .transactions::<()>(SourceOptions::new("jobs", None), "JOB")
        .unwrap();
    let resource = writer
        .stages::<()>(SourceOptions::new("port", None))
        .unwrap();
    let mut last = None;
    for i in 0..80 {
        let start = if i < 40 {
            i * 10
        } else {
            (1u64 << 40) + i * 10
        };
        let long = writer.begin_at(jobs, start, &(), None).unwrap();
        let short = writer
            .begin_at(jobs, start, &(), Some(long.owner()))
            .unwrap();
        writer.end_at(short, start + 1, Status::Ok).unwrap();
        let stage = writer
            .begin_stage_at(resource, long.owner(), start + 2, &())
            .unwrap();
        writer.end_stage_at(stage, start + 4).unwrap();
        writer.end_at(long, start + 5, Status::Aborted).unwrap();
        last = Some((long.id(), short.id(), stage.id()));
        writer.flush().unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    let track = a(TrackRef(jobs.id()));
    app.handle(Command::OpenPipeline { track });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let volna_core::pipeline::Rows::Ready(rows) =
        app.panels.pipeline(panel).unwrap().rows(&app.doc)
    else {
        panic!("pipeline failed to load")
    };
    let (long, short, stage) = last.unwrap();
    let locate = |id| rows.row_of(track.trace, track.item, TransactionRef(id));
    assert_eq!(locate(short), Some(158));
    assert_eq!(locate(stage), Some(159));
    let (_, owner) = rows.get(159).unwrap();
    assert_eq!(owner.id, TransactionRef(long));
    assert_eq!(owner.status, Status::Aborted);
    assert_eq!(rows.get(158).unwrap().1.parent, Some(owner.id));
    let visit = &owner.stages[0];
    assert_eq!(visit.id, TransactionRef(stage));
    assert_eq!(visit.generator, Some(TrackRef(resource.id())));
    assert_eq!(
        (visit.begin, visit.end),
        ((1u64 << 40) + 792, Some((1u64 << 40) + 794))
    );
}
