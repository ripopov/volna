//! Headless viewer tests: feed commands, assert on model state and on the display list.

use volna_trace::session::LoadRequest as TraceRequest;
use vtr::Recorder;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use volna_core::sidebar::TreeNode;
use volna_core::testing::{a, a_all, complete_pending};
use volna_core::trace::TraceId;

use volna_core::app::{Action, App, Command, Event};
use volna_core::document::TraceState;
use volna_core::geometry::{Modifiers, MouseButton, Rect, point};
use volna_core::panels::PanelsCommand;
use volna_core::scene::{MonoMeasure, Prim};
use volna_core::session::{LoadRequest, LoadResult};
use volna_core::sidebar::Key;
use volna_core::testing::ProceduralTrace;
use volna_core::wave::{PointerEvent, RowHeight, WaveMenuKind};
use volna_core::{Instant, Theme};
use volna_trace::data::{
    Bit, Hierarchy, SignalHistory, SignalRef, SignalShape, TraceInfo, WaveValue,
};
use volna_trace::session::{OpenSpec, Session};

struct Source {
    inner: ProceduralTrace,
    hierarchy: Hierarchy,
    loads: AtomicUsize,
    fail: AtomicBool,
}

impl Source {
    fn new(n: usize) -> Arc<Self> {
        let inner = ProceduralTrace::new(n);
        let mut hierarchy = inner.hierarchy().to_builder();
        let mut alias = hierarchy.vars[0].clone();
        alias.name = "alias".into();
        hierarchy.vars.push(alias);
        Arc::new(Self {
            inner,
            hierarchy: hierarchy.finish(),
            loads: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
        })
    }
}

impl Session for Source {
    fn info(&self) -> &TraceInfo {
        self.inner.info()
    }
    fn hierarchy(&self) -> &Hierarchy {
        &self.hierarchy
    }
    fn load_signal(&self, signal: SignalRef) -> anyhow::Result<Arc<dyn SignalHistory>> {
        self.loads.fetch_add(1, SeqCst);
        anyhow::ensure!(!self.fail.load(SeqCst), "test failure");
        self.inner.load_signal(signal)
    }
}

fn frame(app: &mut App, theme: &Theme) {
    app.layout_panel(
        app.panels.focused_id(),
        Rect::from_xywh(0.0, 0.0, 1200.0, 600.0),
        theme,
        1.0,
        &mut MonoMeasure,
    );
    app.render_panel(app.panels.focused_id(), theme, &mut MonoMeasure);
}

fn loaded_app(n: usize) -> (App, Arc<Source>) {
    let source = Source::new(n);
    let mut app = App::new();
    app.set_session(source.clone());
    for request in app.take_requests() {
        app.deliver(request.perform());
    }
    app.handle(Command::Action(Action::NewPanel));
    assert!(app.panels.focused_waves().is_some());
    (app, source)
}

fn loads(app: &App) -> u64 {
    app.doc.traces().get(TraceId::A).unwrap().generation()
}

#[test]
fn missing_initial_sample_is_not_painted_as_a_logic_level() {
    use volna_core::scene::Scene;
    use volna_core::wave::paint::paint_bit_row;
    use volna_core::wave::viewport::Viewport;
    use volna_trace::data::history::VecHistory;
    let mut history = VecHistory {
        shape: SignalShape::Bit,
        times: vec![10],
        values: vec![WaveValue::Bits("1".into())],
        initial: WaveValue::Unavailable,
    };
    let area = Rect::from_xywh(0.0, 0.0, 100.0, 24.0);
    let viewport = Viewport {
        start: 0.0,
        end: 9.0,
    };
    let mut scene = Scene::default();
    paint_bit_row(&history, &viewport, area, &Theme::one_dark(), &mut scene);
    assert!(scene.prims.is_empty(), "no fabricated initial level");
    history.initial = WaveValue::Bits("x".into());
    paint_bit_row(&history, &viewport, area, &Theme::one_dark(), &mut scene);
    assert!(!scene.prims.is_empty(), "recorded X is still drawn");
}

#[test]
fn partially_scrolled_row_backgrounds_are_clipped_below_the_timeline() {
    let (mut app, _) = loaded_app(40);
    app.handle(Command::AddVars(a_all((0..40).collect::<Vec<_>>())));
    complete_pending(&mut app);
    let id = app.panels.focused_id();
    let t = Theme::volna(true);
    app.panels.waves_mut(id).unwrap().selected = [0, 39].into();
    app.panels.waves_mut(id).unwrap().scroll_y = 11.5;
    frame(&mut app, &t);
    let top = app.panels.waves(id).unwrap().last_layout().waves.top();
    let scene = app.render_panel(id, &t, &mut MonoMeasure);
    let mut clips = Vec::new();
    let mut backgrounds = 0;
    for prim in &scene.prims {
        match prim {
            Prim::PushClip(rect) => clips.push(*rect),
            Prim::PopClip => {
                clips.pop().unwrap();
            }
            Prim::Quad { fill, .. } if *fill == t.wave_row_selected || *fill == t.selection.bg => {
                assert!(clips.iter().any(|r| r.top() >= top));
                backgrounds += 1;
            }
            _ => {}
        }
    }
    assert!(backgrounds >= 2);
    assert!(clips.is_empty());
}

#[test]
fn batch_loads_coalesce_and_stale_batches_preserve_new_pending() {
    let (mut app, source) = loaded_app(10);
    app.handle(Command::AddVars(a_all(vec![0, 1, 0])));
    let mut requests = app.take_requests();
    assert_eq!(requests.len(), 1);
    let request = requests.pop().unwrap();
    let LoadRequest::Trace(TraceRequest::Signals { signals, .. }) = &request else {
        panic!("expected batch")
    };
    assert_eq!(signals.len(), 2);
    let stale = request.perform();
    app.set_session(source);
    app.handle(Command::AddVars(a_all(vec![0, 1])));
    app.deliver(stale);
    assert_eq!(app.doc.pending_count(), 2);
    assert!(
        app.panels
            .focused_waves()
            .unwrap()
            .items()
            .iter()
            .all(|row| row.signal().unwrap().history.is_none())
    );
    complete_pending(&mut app);
    assert_eq!(app.doc.pending_count(), 0);
    assert!(
        app.panels
            .focused_waves()
            .unwrap()
            .items()
            .iter()
            .all(|row| row.signal().unwrap().history.is_some())
    );
}

#[test]
fn removing_queued_signals_clears_demand_but_active_loads_survive_readd() {
    let (mut app, source) = loaded_app(10);
    let signal = source.hierarchy.var(0).signal;
    app.handle(Command::AddVars(a_all(vec![0])));
    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::Action(Action::RemoveSelected));
    assert!(app.take_requests().is_empty());
    assert!(!app.doc.is_pending(a(signal)));
    assert_eq!(source.loads.load(SeqCst), 0);

    app.handle(Command::AddVars(a_all(vec![0])));
    let active = app.take_requests().pop().unwrap();
    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::Action(Action::RemoveSelected));
    assert!(app.take_requests().is_empty());
    assert!(app.doc.is_pending(a(signal)));
    app.handle(Command::AddVars(a_all(vec![0])));
    assert!(
        app.take_requests().is_empty(),
        "reuse the active immutable load"
    );
    app.deliver(active.perform());
    assert!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .history
            .is_some()
    );
    assert_eq!(source.loads.load(SeqCst), 1);
}

#[test]
fn removing_one_alias_keeps_the_other_alias_queued() {
    let (mut app, source) = loaded_app(10);
    app.handle(Command::AddVars(a_all(vec![0])));
    app.handle(Command::AddVars(a_all(vec![
        source.hierarchy.var_count() - 1,
    ])));
    frame(&mut app, &Theme::one_dark());
    press_row(&mut app, 1, 0.5, Modifiers::default());
    release(&mut app);
    app.handle(Command::Action(Action::RemoveSelected));
    complete_pending(&mut app);
    assert_eq!(source.loads.load(SeqCst), 1);
    assert_eq!(app.panels.focused_waves().unwrap().items().len(), 1);
    assert!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .history
            .is_some()
    );
}

#[test]
fn aliases_share_pending_and_loaded_histories() {
    let (mut app, source) = loaded_app(10);
    let alias = source.hierarchy.var_count() - 1;
    app.handle(Command::AddVars(a_all(vec![0, alias, 0])));
    assert_eq!(app.doc.pending_count(), 1);
    assert_eq!(app.take_requests().len(), 1);
    let signal = source.hierarchy.var(0).signal;
    let history = source.inner.load_signal(signal).unwrap();
    app.deliver(LoadResult::Signals {
        trace: TraceId::A,
        generation: loads(&app),
        results: vec![(signal, Ok(history.clone()))],
    });
    app.handle(Command::AddVars(a_all(vec![0])));
    assert!(
        app.take_requests().is_empty(),
        "loaded histories are reused"
    );
    assert_eq!(
        app.panels.focused_waves().unwrap().items()[1].name(),
        "alias"
    );
    assert!(
        app.panels
            .focused_waves()
            .unwrap()
            .items()
            .iter()
            .all(|i| Arc::ptr_eq(&history, i.signal().unwrap().history.as_ref().unwrap()))
    );
    let weak = Arc::downgrade(&history);
    let before = weak.strong_count();
    app.close_trace();
    assert_eq!(
        weak.strong_count(),
        before - 2,
        "rows released their histories"
    );
}

#[test]
fn stale_results_cannot_fill_rows_or_clear_new_pending_loads() {
    let (mut app, source) = loaded_app(10);
    app.handle(Command::AddVars(a_all(vec![0])));
    let old = loads(&app);
    let _stale = app.take_requests();
    app.set_session(source.clone());
    app.handle(Command::AddVars(a_all(vec![0])));
    let signal = source.hierarchy.var(0).signal;
    app.deliver(LoadResult::Signals {
        trace: TraceId::A,
        generation: old,
        results: vec![(signal, source.inner.load_signal(signal))],
    });
    app.deliver(LoadResult::Signals {
        trace: TraceId::A,
        generation: old,
        results: vec![(signal, Err(anyhow::anyhow!("old failure")))],
    });
    assert!(app.doc.is_pending(a(signal)));
    assert!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .history
            .is_none()
    );
    assert!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .error
            .is_none()
    );
    complete_pending(&mut app);
    assert!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .history
            .is_some()
    );
}

#[test]
fn retry_menu_reloads_aliases_without_adding_rows_or_changing_ready_data() {
    use volna_core::wave::model::MenuAction;
    let (mut app, source) = loaded_app(10);
    source.fail.store(true, SeqCst);
    app.handle(Command::AddVars(a_all(vec![
        0,
        source.hierarchy.var_count() - 1,
    ])));
    complete_pending(&mut app);
    source.fail.store(false, SeqCst);
    app.handle(Command::AddVars(a_all(vec![1])));
    complete_pending(&mut app);
    let panel = app.panels.focused_id();
    let ready = app.panels.waves(panel).unwrap().items()[2]
        .signal()
        .unwrap()
        .history
        .clone()
        .unwrap();
    app.panels
        .waves_mut(panel)
        .unwrap()
        .open_signal_menu(&app.doc, 0, point(100.0, 100.0));
    assert!(
        app.panels
            .waves(panel)
            .unwrap()
            .menu
            .as_ref()
            .unwrap()
            .items()
            .any(|item| item.action == MenuAction::RetryLoad)
    );
    app.handle(Command::MenuSelect(panel, MenuAction::RetryLoad));
    assert!(
        app.panels
            .waves(panel)
            .unwrap()
            .items()
            .iter()
            .all(|row| row.signal().unwrap().error.is_none())
    );
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 3);
    let mut requests = app.take_requests();
    assert_eq!(requests.len(), 1);
    let request = requests.pop().unwrap();
    let LoadRequest::Trace(TraceRequest::Signals { signals, .. }) = &request else {
        panic!("signal request")
    };
    assert_eq!(signals, &[source.hierarchy.var(0).signal]);
    app.deliver(request.perform());
    let rows = &app.panels.waves(panel).unwrap().items();
    assert!(Arc::ptr_eq(
        rows[0].signal().unwrap().history.as_ref().unwrap(),
        rows[1].signal().unwrap().history.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        rows[2].signal().unwrap().history.as_ref().unwrap(),
        &ready
    ));
    assert_eq!(source.loads.load(SeqCst), 3);
    app.panels
        .waves_mut(panel)
        .unwrap()
        .open_signal_menu(&app.doc, 0, point(100.0, 100.0));
    assert!(
        !app.panels
            .waves(panel)
            .unwrap()
            .menu
            .as_ref()
            .unwrap()
            .items()
            .any(|item| item.action == MenuAction::RetryLoad)
    );
    app.handle(Command::MenuSelect(panel, MenuAction::RetryLoad));
    assert!(
        app.take_requests().is_empty(),
        "a stale retry cannot reload ready data"
    );
}

#[test]
fn failed_loads_can_retry_for_all_alias_rows() {
    let (mut app, source) = loaded_app(10);
    source.fail.store(true, SeqCst);
    app.handle(Command::AddVars(a_all(vec![
        0,
        source.hierarchy.var_count() - 1,
    ])));
    complete_pending(&mut app);
    assert!(
        app.panels.focused_waves().unwrap().items().iter().all(|i| i
            .signal()
            .unwrap()
            .error
            .is_some())
    );
    source.fail.store(false, SeqCst);
    let panel = app.panels.focused_id();
    app.panels
        .waves_mut(panel)
        .unwrap()
        .open_signal_menu(&app.doc, 0, point(100.0, 100.0));
    app.handle(Command::MenuSelect(
        panel,
        volna_core::wave::model::MenuAction::RetryLoad,
    ));
    complete_pending(&mut app);
    assert_eq!(source.loads.load(SeqCst), 2);
    assert!(
        app.panels.focused_waves().unwrap().items().iter().all(|i| i
            .signal()
            .unwrap()
            .error
            .is_none()
            && i.signal().unwrap().history.is_some())
    );
}

#[test]
fn latest_open_wins_and_a_stale_open_cannot_replace_the_trace() {
    let mut app = App::new();
    app.open_bytes("slow.vtr".into(), Vec::new());
    let slow = app.take_requests().pop().unwrap();
    let LoadRequest::Open {
        generation: slow_gen,
        ..
    } = slow
    else {
        panic!("expected an open request");
    };
    assert!(matches!(app.trace_state(), TraceState::Loading { .. }));
    let current = ProceduralTrace::session(7);
    app.open_bytes("current.vtr".into(), Vec::new());
    let new = app.take_requests().pop().unwrap();
    let LoadRequest::Open {
        generation: new_gen,
        ..
    } = new
    else {
        panic!("expected an open request");
    };
    app.deliver(LoadResult::Opened {
        trace: TraceId::A,
        generation: new_gen,
        result: Ok(current.clone()),
    });
    app.deliver(LoadResult::Opened {
        trace: TraceId::A,
        generation: slow_gen,
        result: Ok(ProceduralTrace::session(100)),
    });
    assert!(matches!(app.trace_state(), TraceState::Loaded(s) if Arc::ptr_eq(&s, &current)));
    assert!(app.panels.focused().kind.is_start(), "no rows were added");
}

#[test]
fn closing_invalidates_pending_success_and_error() {
    let mut app = App::new();
    for fail in [false, true] {
        app.open_bytes("t.vtr".into(), Vec::new());
        let LoadRequest::Open { generation, .. } = app.take_requests().pop().unwrap() else {
            panic!("expected an open request");
        };
        app.close_trace();
        let result = if fail {
            Err(anyhow::anyhow!("late error"))
        } else {
            Ok(ProceduralTrace::session(10))
        };
        app.deliver(LoadResult::Opened {
            trace: TraceId::A,
            generation,
            result,
        });
        assert!(matches!(app.trace_state(), TraceState::Empty));
    }
}

#[test]
fn open_errors_are_reported_and_a_later_open_recovers() {
    let mut app = App::new();
    app.open_bytes("bad.vtr".into(), vec![0; 16]);
    complete_pending(&mut app);
    assert!(matches!(app.trace_state(), TraceState::Error(e) if !e.is_empty()));
    app.open_bytes("good.vtr".into(), Vec::new());
    volna_core::testing::complete_open(&mut app, ProceduralTrace::session(10));
    assert!(app.doc.is_loaded());
    assert!(app.panels.focused().kind.is_start());
}

#[test]
fn open_events_coalesce() {
    let mut app = App::new();
    app.open_bytes("t.vtr".into(), Vec::new());
    volna_core::testing::complete_open(&mut app, ProceduralTrace::session(1000));
    let events = app.take_events();
    assert_eq!(
        events,
        vec![
            Event::Changed,
            Event::LayoutChanged {
                revision: app.panels.revision()
            }
        ]
    );
}

#[test]
fn clicking_a_late_waveform_places_the_cursor_on_the_exact_tick() {
    use volna_core::app::SettingsCommand;
    use volna_core::settings::Value;
    use volna_core::wave::Viewport;

    let origin = 1u64 << 53;
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut writer = vtr::Writer::create(file.path()).unwrap();
    let signal = writer
        .signal(
            vtr::SourceOptions::new("valid", None),
            vtr::SignalKind::Bits {
                width: 1,
                states: 2,
            },
            vtr::VarType::Wire,
            vtr::Direction::Output,
        )
        .unwrap();
    for (offset, value) in [(0, 0), (513, 1), (1024, 0)] {
        writer.advance_time(origin + offset).unwrap();
        writer.emit_u64(signal, value).unwrap();
    }
    writer.close().unwrap();

    let mut app = App::new();
    app.handle(Command::Open(OpenSpec::Path(file.path().into())));
    complete_pending(&mut app);
    app.handle(Command::AddVars(a_all(vec![0])));
    complete_pending(&mut app);
    app.handle(Command::Settings(SettingsCommand::Set {
        id: "waves.snapPixels".into(),
        value: Value::Integer(0),
    }));
    app.doc.shared.viewport.set(Viewport {
        start: origin as f64,
        end: (origin + 1024) as f64,
    });

    frame(&mut app, &Theme::one_dark());
    let layout = app.panels.focused_waves().unwrap().last_layout();
    let x = layout.waves.left() + layout.waves.width() * (513.0 / 1024.0);
    let panel = app.panels.focused_id();
    app.handle(Command::Pointer(
        panel,
        PointerEvent::Down {
            position: point(x, layout.row_y(0) + 12.0),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(panel, PointerEvent::Up));

    assert_eq!(app.doc.shared.cursor, Some(origin + 513));
}

#[test]
fn cursor_markers_and_selection_follow_the_document() {
    let (mut app, _) = loaded_app(100);
    let theme = Theme::one_dark();
    app.handle(Command::AddVars(a_all(vec![0, 1, 2])));
    app.handle(Command::Action(Action::SelectAll));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let layout = app.panels.focused_waves().unwrap().last_layout().clone();
    let p = point(layout.waves.left() + 300.0, layout.row_y(1) + 12.0);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: p,
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(app.panels.focused_id(), PointerEvent::Up));
    let cursor = app.doc.shared.cursor.expect("cursor set");
    assert_eq!(
        app.panels
            .focused_waves()
            .unwrap()
            .selected
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    app.handle(Command::Action(Action::ClearSelection));
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: p,
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(app.panels.focused_id(), PointerEvent::Up));
    assert_eq!(
        app.panels
            .focused_waves()
            .unwrap()
            .selected
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![1]
    );
    app.handle(Command::Action(Action::AddOrRenameMarker));
    app.handle(Command::Action(Action::AddOrRenameMarker));
    assert_eq!(app.doc.markers().len(), 1, "duplicate marker is ignored");
    assert_eq!(app.doc.markers()[0].time, cursor);
    frame(&mut app, &theme);
    assert!(
        app.scene().texts().any(|t| t == "1"),
        "marker chip is painted"
    );
    let chip = app
        .panels
        .focused_waves()
        .unwrap()
        .last_layout()
        .marker_lane
        .chips[0]
        .rect;
    let chip_p = point(chip.left() + 2.0, chip.top() + 2.0);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: chip_p,
            button: MouseButton::Left,
            modifiers: Modifiers {
                shift: true,
                ..Default::default()
            },
        },
    ));
    app.handle(Command::Pointer(app.panels.focused_id(), PointerEvent::Up));
    assert_eq!(app.doc.markers().len(), 1, "Shift-click keeps the marker");
    app.handle(Command::Action(Action::RemoveMarkerAtCursor));
    assert!(app.doc.markers().is_empty());
    frame(&mut app, &theme);
    app.take_events();
    app.handle(Command::Action(Action::RemoveMarkerAtCursor));
    assert!(
        app.take_events()
            .contains(&Event::Announce("No marker at the cursor".into())),
        "⇧M with no marker at the cursor says so"
    );
    app.handle(Command::Action(Action::ClearSelection));
    assert!(app.panels.focused_waves().unwrap().selected.is_empty());
    assert_eq!(app.doc.shared.cursor, Some(cursor));
    app.handle(Command::Action(Action::ClearSelection));
    assert_eq!(app.doc.shared.cursor, None);
    let name_p = |row: usize| point(layout.names.left() + 20.0, layout.row_y(row) + 12.0);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: name_p(0),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: name_p(2),
            button: MouseButton::Left,
            modifiers: Modifiers {
                shift: true,
                ..Default::default()
            },
        },
    ));
    assert_eq!(
        app.panels
            .focused_waves()
            .unwrap()
            .selected
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    app.handle(Command::Action(Action::RemoveSelected));
    assert!(app.panels.focused_waves().unwrap().items().is_empty());
}

#[test]
fn shift_wheel_scrolls_rows_without_panning_time() {
    let (mut app, _) = loaded_app(1000);
    volna_core::testing::add_signal_copies(&mut app, &[volna_core::testing::a(0)], 80);
    complete_pending(&mut app);
    frame(&mut app, &Theme::one_dark());
    let panel = app.panels.focused_id();
    let w = app.panels.focused_waves().unwrap();
    let before = w.viewport(&app.doc);
    let position = point(w.last_layout().waves.left() + 100.0, 180.0);
    assert!(w.last_layout().max_scroll > 100.0);
    for (dx, dy, expected) in [(0.0, -40.0, 40.0), (-40.0, 0.0, 80.0)] {
        app.handle(Command::Pointer(
            panel,
            PointerEvent::Wheel {
                position,
                dx,
                dy,
                modifiers: Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
                precise: false,
            },
        ));
        let w = app.panels.focused_waves().unwrap();
        assert_eq!(w.scroll_y, expected);
        assert_eq!(w.viewport(&app.doc), before);
        assert!(!app.is_animating());
    }
}

#[test]
fn command_drag_selects_time_even_with_vertical_drift() {
    let (mut app, _) = loaded_app(1000);
    frame(&mut app, &Theme::one_dark());
    let panel = app.panels.focused_id();
    let area = app.panels.focused_waves().unwrap().last_layout().waves;
    let now = Instant::now();
    app.handle_at(
        Command::Pointer(
            panel,
            PointerEvent::Down {
                position: point(area.left() + 50.0, area.top() + 100.0),
                button: MouseButton::Left,
                modifiers: Modifiers {
                    control: true,
                    platform: true,
                    ..Modifiers::default()
                },
            },
        ),
        now,
    );
    assert!(matches!(
        app.panels.focused_waves().unwrap().drag,
        Some(volna_core::wave::model::Drag::ZoomRange { .. })
    ));
    assert_eq!(app.panels.focused_waves().unwrap().cursor(&app.doc), None);
    app.handle_at(
        Command::Pointer(
            panel,
            PointerEvent::Move {
                position: point(area.left() + 150.0, area.top() + 250.0),
            },
        ),
        now,
    );
    app.handle_at(Command::Pointer(panel, PointerEvent::Up), now);
    assert!(app.is_animating());
    let full_width = app.doc.limits().1 as f64 - app.doc.limits().0 as f64;
    app.tick(now + Duration::from_secs(1));
    let selected = app.panels.focused_waves().unwrap().viewport(&app.doc);
    assert!((selected.width() - full_width * 100.0 / f64::from(area.width())).abs() < 1e-3);
}

#[test]
fn repeated_navigation_accumulates_before_animation_frames() {
    let (mut app, _) = loaded_app(1000);
    frame(&mut app, &Theme::one_dark());
    let now = Instant::now();
    let full = app.panels.focused_waves().unwrap().viewport(&app.doc);
    app.handle_at(Command::Action(Action::ZoomIn), now);
    app.handle_at(Command::Action(Action::ZoomIn), now);
    app.tick(now + Duration::from_secs(1));
    let zoomed = app.panels.focused_waves().unwrap().viewport(&app.doc);
    assert!((zoomed.width() - full.width() / 4.0).abs() < 1e-6);
    app.handle_at(
        Command::Action(Action::PanRight),
        now + Duration::from_secs(1),
    );
    app.handle_at(
        Command::Action(Action::PanRight),
        now + Duration::from_secs(1),
    );
    app.tick(now + Duration::from_secs(2));
    let panned = app.panels.focused_waves().unwrap().viewport(&app.doc);
    assert!((panned.start - zoomed.start - zoomed.width() / 2.0).abs() < 1e-6);
}

#[test]
fn area_gesture_previews_then_zooms_in_either_direction_and_escape_cancels() {
    for reverse in [false, true] {
        let (mut app, _) = loaded_app(1000);
        let theme = Theme::one_dark();
        frame(&mut app, &theme);
        let panel = app.panels.focused_id();
        let waves = app.panels.focused_waves().unwrap();
        let full = waves.viewport(&app.doc);
        let area = waves.last_layout().waves;
        let a = point(area.left() + area.width() * 0.25, area.top() + 40.0);
        let b = point(area.left() + area.width() * 0.75, a.y);
        let (a, b) = if reverse { (b, a) } else { (a, b) };
        let now = Instant::now();
        app.handle_at(
            Command::Pointer(
                panel,
                PointerEvent::Down {
                    position: a,
                    button: MouseButton::Left,
                    modifiers: Modifiers {
                        control: true,
                        ..Modifiers::default()
                    },
                },
            ),
            now,
        );
        app.handle_at(
            Command::Pointer(panel, PointerEvent::Move { position: b }),
            now,
        );
        assert_eq!(app.panels.focused_waves().unwrap().viewport(&app.doc), full);
        frame(&mut app, &theme);
        app.handle_at(Command::Pointer(panel, PointerEvent::Up), now);
        assert!(app.is_animating());
        app.tick(now + Duration::from_secs(1));
        let selected = app.panels.focused_waves().unwrap().viewport(&app.doc);
        assert!((selected.start - full.start - full.width() * 0.25).abs() < 1e-3);
        assert!((selected.width() - full.width() * 0.5).abs() < 1e-3);
        app.handle(Command::Pointer(
            panel,
            PointerEvent::Down {
                position: a,
                button: MouseButton::Left,
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
            },
        ));
        app.handle(Command::Pointer(panel, PointerEvent::Move { position: b }));
        app.handle(Command::Action(Action::ClearSelection));
        app.handle(Command::Pointer(panel, PointerEvent::Up));
        assert!(!app.is_animating());
        assert_eq!(
            app.panels.focused_waves().unwrap().viewport(&app.doc),
            selected
        );
    }
}

#[test]
fn zoom_pan_and_fit_are_deterministic_with_an_explicit_clock() {
    let (mut app, _) = loaded_app(1000);
    let theme = Theme::one_dark();
    app.handle(Command::AddVars(a_all(vec![0])));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let full = app.panels.focused_waves().unwrap().viewport(&app.doc);
    let t0 = Instant::now();
    app.handle_at(Command::Action(Action::ZoomIn), t0);
    assert!(app.is_animating());
    assert!(app.tick(t0 + Duration::from_millis(50)));
    assert!(!app.tick(t0 + Duration::from_millis(500)));
    let zoomed = app.panels.focused_waves().unwrap().viewport(&app.doc);
    assert!(
        (zoomed.width() - full.width() / 2.0).abs() < 1.0,
        "{zoomed:?} vs {full:?}"
    );
    app.handle_at(Command::Action(Action::PanRight), t0);
    app.tick(t0 + Duration::from_secs(1));
    let panned = app.panels.focused_waves().unwrap().viewport(&app.doc);
    assert!(panned.start > zoomed.start);
    assert!((panned.width() - zoomed.width()).abs() < 1e-6);
    let layout = app.panels.focused_waves().unwrap().last_layout().clone();
    let before = app.panels.focused_waves().unwrap().viewport(&app.doc).start;
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: point(layout.waves.left() + 400.0, layout.waves.top() + 12.0),
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Move {
            position: point(layout.waves.left() + 300.0, layout.waves.top() + 12.0),
        },
    ));
    app.handle(Command::Pointer(app.panels.focused_id(), PointerEvent::Up));
    assert!(
        app.panels.focused_waves().unwrap().viewport(&app.doc).start > before,
        "drag left pans right"
    );
    let dragged = app.panels.focused_waves().unwrap().viewport(&app.doc);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Wheel {
            position: point(layout.waves.left() + 100.0, layout.waves.top() + 10.0),
            dx: 0.0,
            dy: -120.0,
            modifiers: Modifiers {
                control: true,
                ..Default::default()
            },
            precise: false,
        },
    ));
    assert!(!app.is_animating());
    assert!(
        app.panels
            .focused_waves()
            .unwrap()
            .viewport(&app.doc)
            .width()
            > dragged.width()
    );
    app.handle_at(Command::Action(Action::ZoomFit), t0);
    app.tick(t0 + Duration::from_secs(1));
    let fitted = app.panels.focused_waves().unwrap().viewport(&app.doc);
    let width = f64::from(layout.waves.width());
    assert!(
        (fitted.x_of(full.start, width) - 12.0).abs() < 1e-6,
        "{fitted:?}"
    );
    assert!((fitted.x_of(full.end, width) - (width - 12.0)).abs() < 1e-6);
    let scene = app.render_panel(app.panels.focused_id(), &theme, &mut MonoMeasure);
    let shades = scene
        .quads()
        .filter(|(_, color)| *color == theme.wave_outside)
        .map(|(rect, _)| rect.width())
        .collect::<Vec<_>>();
    assert_eq!(shades.len(), 2, "{shades:?}");
    assert!(shades.iter().all(|w| (w - 12.0).abs() < 1.0));
    let status = app.status();
    assert!(status.px_per.as_deref().unwrap().starts_with("1 px = "));
}

struct Burst;

impl SignalHistory for Burst {
    fn shape(&self) -> SignalShape {
        SignalShape::Bit
    }
    fn len(&self) -> usize {
        1002
    }
    fn time(&self, i: usize) -> u64 {
        match i {
            0 => 0,
            1001 => 100_000,
            i => 50_000 + i as u64,
        }
    }
    fn value(&self, i: Option<usize>) -> WaveValue {
        WaveValue::Bits(if i.is_some_and(|i| i % 2 == 1) {
            "1".into()
        } else {
            "0".into()
        })
    }
    fn bit(&self, i: Option<usize>) -> Bit {
        if i.is_some_and(|i| i % 2 == 1) {
            Bit::One
        } else {
            Bit::Zero
        }
    }
}

struct BurstSource {
    info: TraceInfo,
    hierarchy: Hierarchy,
}

impl BurstSource {
    fn new() -> Arc<Self> {
        let synth = ProceduralTrace::new(10);
        let mut hierarchy = synth.hierarchy().to_builder();
        hierarchy.vars.truncate(1);
        hierarchy.vars[0].shape = SignalShape::Bit;
        hierarchy
            .scopes
            .iter_mut()
            .for_each(|s| s.vars.retain(|&v| v == 0));
        Arc::new(Self {
            info: TraceInfo {
                design_id: None,
                name: "burst".into(),
                timescale: -9,
                time_range: (0, 100_000),
                signal_count: 1,
                change_count: Some(1002),
                time_unit: None,
            },
            hierarchy: hierarchy.finish(),
        })
    }
}

impl Session for BurstSource {
    fn info(&self) -> &TraceInfo {
        &self.info
    }
    fn hierarchy(&self) -> &Hierarchy {
        &self.hierarchy
    }
    fn load_signal(&self, _: SignalRef) -> anyhow::Result<Arc<dyn SignalHistory>> {
        Ok(Arc::new(Burst))
    }
}

#[test]
fn dense_columns_collapse_into_one_band_and_zooming_in_resolves_edges() {
    let theme = Theme::one_dark();
    let mut app = App::new();
    app.set_session(BurstSource::new());
    app.handle(Command::AddVars(a_all(vec![0])));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let aliased =
        |c: &volna_core::Color| c.with_alpha(1.0) == theme.wave_signal && (0.3..1.0).contains(&c.a);
    let dense: Vec<_> = app.scene().quads().filter(|(_, c)| aliased(c)).collect();
    assert!(!dense.is_empty());
    for pair in dense.windows(2) {
        assert!(
            (pair[0].0.right() - pair[1].0.left()).abs() < 0.001,
            "the burst forms a contiguous band: {dense:?}"
        );
    }
    assert!(
        dense.iter().any(|(_, c)| (c.a - 0.75).abs() < 0.02),
        "saturated: {:?}",
        dense[0].1
    );
    let layout = app.panels.focused_waves().unwrap().last_layout().clone();
    let expected_w = 1000.0 / 100_000.0 * f64::from(layout.waves.width());
    let band = Rect::from_xywh(
        dense[0].0.left(),
        dense[0].0.top(),
        dense.last().unwrap().0.right() - dense[0].0.left(),
        dense[0].0.height(),
    );
    assert!(
        (f64::from(band.width()) - expected_w).abs() <= 2.0,
        "band {band:?} vs {expected_w}"
    );
    let t0 = Instant::now();
    app.doc.shared.viewport.value.start = 50_100.0;
    app.doc.shared.viewport.value.end = 50_120.0;
    let _ = t0;
    frame(&mut app, &theme);
    assert!(app.scene().quads().all(|(_, c)| !aliased(&c)));
    let edges = app
        .scene()
        .quads()
        .filter(|(r, c)| r.width() == 1.0 && r.height() > 2.0 && *c == theme.wave_signal)
        .map(|(r, _)| r)
        .collect::<Vec<_>>();
    assert_eq!(
        edges.len(),
        20,
        "one vertical edge per change in the half-open window"
    );
    let layout = app.panels.focused_waves().unwrap().last_layout();
    for (edge, tick) in edges.iter().zip(0..20) {
        let expected = layout.waves.left() + tick as f32 / 20.0 * layout.waves.width();
        assert!((edge.left() - expected).abs() < 0.001);
    }
}

#[test]
fn format_menu_and_translator_cycle() {
    let (mut app, _) = loaded_app(100);
    let theme = Theme::one_dark();
    let vector = app
        .doc
        .hierarchy(TraceId::A)
        .unwrap()
        .vars()
        .position(|v| matches!(v.shape, SignalShape::Vector { .. }))
        .expect("a vector variable");
    app.handle(Command::AddVars(a_all(vec![vector])));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let position = name_point(&app, 0, 0.5);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position,
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
        },
    ));
    let menu = app
        .panels
        .focused_waves()
        .unwrap()
        .menu
        .clone()
        .expect("menu opened");
    assert_eq!(menu.kind, WaveMenuKind::Signal);
    assert!(menu.items().any(volna_core::wave::MenuItem::is_checked));
    assert!(app.debug_state().contains("menu=true"));
    let before = app.panels.focused_waves().unwrap().items()[0]
        .signal()
        .unwrap()
        .translator
        .id();
    let other = menu
        .items()
        .find(|i| {
            !i.is_checked() && matches!(i.action, volna_core::wave::model::MenuAction::Format(_))
        })
        .unwrap()
        .action
        .clone();
    let volna_core::wave::model::MenuAction::Format(ref format) = other else {
        panic!("format choice");
    };
    app.handle(Command::MenuSelect(app.panels.focused_id(), other.clone()));
    assert!(app.panels.focused_waves().unwrap().menu.is_none());
    assert_eq!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .translator
            .id(),
        format
    );
    assert_ne!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .translator
            .id(),
        before
    );
    app.handle(Command::Action(Action::CycleFormat));
    assert_ne!(
        app.panels.focused_waves().unwrap().items()[0]
            .signal()
            .unwrap()
            .translator
            .id(),
        format
    );
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position,
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
        },
    ));
    assert!(app.panels.focused_waves().unwrap().menu.is_some());
    app.handle(Command::Action(Action::ClearSelection));
    assert!(app.panels.focused_waves().unwrap().menu.is_none());
    assert!(!app.panels.focused_waves().unwrap().selected.is_empty());
}

#[test]
fn signal_name_menu_opens_and_removes_the_selected_signal_group() {
    use volna_core::table::TableSource;
    use volna_core::wave::model::MenuAction;

    let (mut app, _) = loaded_app(100);
    app.handle(Command::AddVars(a_all(vec![0, 1, 2])));
    app.handle(Command::Action(Action::SelectAll));
    complete_pending(&mut app);
    frame(&mut app, &Theme::one_dark());
    let waves = app.panels.focused_id();
    let position = {
        let layout = app.panels.waves(waves).unwrap().last_layout();
        point(
            layout.names.left() + 20.0,
            layout.row_y(1) + layout.row_h / 2.0,
        )
    };
    app.handle(Command::Pointer(
        waves,
        PointerEvent::Down {
            position,
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
        },
    ));
    let panel = app.panels.waves(waves).unwrap();
    assert_eq!(
        panel.selected.iter().copied().collect::<Vec<_>>(),
        [0, 1, 2]
    );
    let menu = panel.menu.as_ref().expect("signal menu opened");
    assert_eq!(menu.kind, WaveMenuKind::Signal);
    assert!(
        menu.items()
            .any(|item| item.action == MenuAction::OpenTable)
    );
    app.handle(Command::MenuSelect(waves, MenuAction::OpenTable));
    let table = app.panels.focused().kind.table().expect("table opened");
    let TableSource::Signals(signals) = &table.source else {
        panic!("signal table");
    };
    assert_eq!(signals.len(), 3);
    assert!(app.panels.waves(waves).unwrap().menu.is_none());

    app.handle(Command::Panels(PanelsCommand::Focus(waves)));
    app.handle(Command::OpenSignalMenu(waves));
    assert_eq!(
        app.panels.waves(waves).unwrap().menu.as_ref().unwrap().kind,
        WaveMenuKind::Signal
    );
    app.handle(Command::MenuSelect(waves, MenuAction::RemoveSignals));
    let panel = app.panels.waves(waves).unwrap();
    assert!(panel.items().is_empty());
    assert!(panel.selected.is_empty());
    assert!(panel.menu.is_none());
}

#[test]
fn signal_context_menu_targets_the_same_rows_from_every_metadata_column() {
    use volna_core::wave::model::MenuAction;

    for column in 0..3 {
        for target in [1, 2] {
            let (mut app, _) = loaded_app(100);
            app.handle(Command::AddVars(a_all(vec![0, 1, 2])));
            complete_pending(&mut app);
            frame(&mut app, &Theme::one_dark());
            let waves = app.panels.focused_id();
            let names = row_names(&app, waves);

            press_row(&mut app, 0, 0.5, Modifiers::default());
            release(&mut app);
            press_row(
                &mut app,
                1,
                0.5,
                Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
            );
            release(&mut app);

            let layout = app.panels.waves(waves).unwrap().last_layout();
            let rect = [layout.scopes, layout.names, layout.values][column];
            let position = point(
                rect.left() + rect.width() / 2.0,
                layout.row_y(target) + layout.row_height(target) / 2.0,
            );
            app.handle(Command::Pointer(
                waves,
                PointerEvent::Down {
                    position,
                    button: MouseButton::Right,
                    modifiers: Modifiers::default(),
                },
            ));
            let menu = app
                .panels
                .waves(waves)
                .unwrap()
                .menu
                .as_ref()
                .expect("signal menu");
            assert!(
                menu.items()
                    .any(|item| matches!(item.action, MenuAction::RowHeight(_)))
            );
            app.handle(Command::MenuSelect(waves, MenuAction::RemoveSignals));
            let expected = if target == 1 {
                vec![names[2].clone()]
            } else {
                names[..2].to_vec()
            };
            assert_eq!(row_names(&app, waves), expected);
        }
    }
}

fn height_checks(app: &App) -> Vec<u8> {
    app.panels
        .focused_waves()
        .unwrap()
        .menu
        .as_ref()
        .unwrap()
        .items()
        .filter(|item| item.is_checked())
        .filter_map(|item| match item.action {
            volna_core::wave::model::MenuAction::RowHeight(h) => Some(h.multiple()),
            _ => None,
        })
        .collect()
}

fn heights(app: &App) -> Vec<u8> {
    app.panels
        .focused_waves()
        .unwrap()
        .items()
        .iter()
        .map(|item| item.height().multiple())
        .collect()
}

#[test]
fn height_submenu_resizes_the_selection_and_rows_lay_out_paint_and_hit_test_tall() {
    use volna_core::wave::model::MenuAction;
    let theme = Theme::one_dark();
    let (mut app, _) = loaded_app(100);
    app.handle(Command::AddVars(a_all(vec![0, 1, 2, 3])));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let waves = app.panels.focused_id();
    let row_h = app.panels.waves(waves).unwrap().last_layout().row_h;

    app.handle(Command::Action(Action::ClearSelection));
    let layout = app.panels.waves(waves).unwrap().last_layout().clone();
    app.handle(Command::Pointer(
        waves,
        PointerEvent::Down {
            position: point(layout.names.left() + 20.0, layout.row_y(1) + row_h / 2.0),
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
        },
    ));
    assert_eq!(height_checks(&app), [1]);
    app.handle(Command::MenuSelect(
        waves,
        MenuAction::RowHeight(RowHeight::try_from(4).unwrap()),
    ));
    assert!(app.panels.waves(waves).unwrap().menu.is_none());
    assert_eq!(heights(&app), [1, 4, 1, 1]);

    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::OpenSignalMenu(waves));
    assert_eq!(height_checks(&app), Vec::<u8>::new());
    app.handle(Command::MenuSelect(
        waves,
        MenuAction::RowHeight(RowHeight::try_from(2).unwrap()),
    ));
    assert_eq!(heights(&app), [2, 2, 2, 2]);
    app.handle(Command::OpenSignalMenu(waves));
    assert_eq!(height_checks(&app), [2]);
    app.handle(Command::MenuDismiss(waves));

    app.handle(Command::Action(Action::ClearSelection));
    frame(&mut app, &theme);
    let layout = app.panels.waves(waves).unwrap().last_layout().clone();
    app.handle(Command::Pointer(
        waves,
        PointerEvent::Down {
            position: point(layout.names.left() + 20.0, layout.row_y(2) + row_h),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    assert_eq!(
        app.panels
            .waves(waves)
            .unwrap()
            .selected
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        [2]
    );
    app.handle(Command::OpenSignalMenu(waves));
    app.handle(Command::MenuSelect(
        waves,
        MenuAction::RowHeight(RowHeight::try_from(8).unwrap()),
    ));
    assert_eq!(heights(&app), [2, 2, 8, 2]);
    frame(&mut app, &theme);
    let layout = app.panels.waves(waves).unwrap().last_layout().clone();
    let top = layout.names.top();
    assert_eq!(
        (0..4)
            .map(|row| (layout.row_y(row) - top) / row_h)
            .collect::<Vec<_>>(),
        [0.0, 2.0, 4.0, 12.0]
    );
    assert_eq!(layout.row_height(2), 8.0 * row_h);
    assert_eq!(layout.row_at(layout.row_y(2) + 7.5 * row_h), Some(2));
    assert_eq!(layout.row_at(layout.row_y(3) + 0.5 * row_h), Some(3));
    app.handle(Command::Pointer(
        waves,
        PointerEvent::Down {
            position: point(layout.waves.left() + 50.0, layout.row_y(2) + 7.5 * row_h),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(waves, PointerEvent::Up));
    assert!(app.panels.waves(waves).unwrap().selected.contains(&2));

    let name = app.panels.waves(waves).unwrap().items()[2]
        .name()
        .to_owned();
    let scene = app.render_panel(waves, &theme, &mut MonoMeasure);
    let wave_row = Rect::new(
        point(layout.waves.left(), layout.row_y(2)),
        volna_core::geometry::size(layout.waves.width(), 8.0 * row_h),
    );
    assert!(scene.prims.iter().any(|prim| matches!(
        prim,
        Prim::Quad { rect, fill, .. } if *rect == wave_row && *fill == theme.wave_row_selected
    )));
    let name_line = scene.prims.iter().find_map(|prim| match prim {
        Prim::Text {
            origin,
            height,
            text,
            ..
        } if *text == name => Some((origin.y, *height)),
        _ => None,
    });
    assert_eq!(name_line, Some((layout.row_y(2), row_h)));
    let trace_bottom = scene
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Quad { rect, .. }
                if rect.left() >= layout.waves.left()
                    && rect.top() >= wave_row.top()
                    && rect.bottom() <= wave_row.bottom() =>
            {
                Some(rect.bottom())
            }
            _ => None,
        })
        .fold(0.0f32, f32::max);
    assert!(
        trace_bottom > layout.row_y(2) + 6.0 * row_h,
        "the waveform fills the tall row"
    );
}

#[test]
fn row_height_actions_step_presets_and_keep_the_anchor_row_on_screen() {
    let theme = Theme::one_dark();
    let (mut app, _) = loaded_app(100);
    volna_core::testing::add_signal_copies(&mut app, &[volna_core::testing::a(0)], 60);
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let waves = app.panels.focused_id();
    let row_h = app.panels.waves(waves).unwrap().last_layout().row_h;
    {
        let w = app.panels.focused_waves_mut().unwrap();
        w.scroll_y = 20.0 * row_h;
        w.selected = [5, 30].into();
        w.anchor = Some(30);
    }
    frame(&mut app, &theme);
    let before = app.panels.waves(waves).unwrap().last_layout().row_y(30);
    for (action, expected) in [
        (Action::IncreaseRowHeight, 2),
        (Action::IncreaseRowHeight, 3),
        (Action::IncreaseRowHeight, 4),
        (Action::IncreaseRowHeight, 8),
        (Action::IncreaseRowHeight, 16),
        (Action::IncreaseRowHeight, 32),
        (Action::IncreaseRowHeight, 32),
        (Action::DecreaseRowHeight, 16),
        (Action::DecreaseRowHeight, 8),
        (Action::DecreaseRowHeight, 4),
        (Action::ResetRowHeight, 1),
        (Action::DecreaseRowHeight, 1),
        (Action::IncreaseRowHeight, 2),
    ] {
        app.handle(Command::Action(action));
        let h = heights(&app);
        assert_eq!((h[5], h[30], h[6]), (expected, expected, 1), "{action:?}");
        frame(&mut app, &theme);
        assert_eq!(
            app.panels.waves(waves).unwrap().last_layout().row_y(30),
            before,
            "{action:?}"
        );
    }
}

fn row_names(app: &App, panel: volna_core::panels::PanelId) -> Vec<String> {
    app.panels
        .waves(panel)
        .unwrap()
        .items()
        .iter()
        .map(|item| item.name().to_owned())
        .collect()
}

fn name_point(app: &App, row: usize, frac: f32) -> volna_core::geometry::Point {
    let layout = app.panels.focused_waves().unwrap().last_layout();
    point(
        layout.names.left() + 60.0,
        layout.row_y(row) + layout.row_height(row) * frac,
    )
}

fn press(app: &mut App, position: volna_core::geometry::Point, modifiers: Modifiers) {
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position,
            button: MouseButton::Left,
            modifiers,
        },
    ));
}

fn move_to(app: &mut App, position: volna_core::geometry::Point) {
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Move { position },
    ));
}

fn press_row(app: &mut App, row: usize, frac: f32, modifiers: Modifiers) {
    press(app, name_point(app, row, frac), modifiers);
}

fn move_row(app: &mut App, row: usize, frac: f32) {
    move_to(app, name_point(app, row, frac));
}

fn release(app: &mut App) {
    app.handle(Command::Pointer(app.panels.focused_id(), PointerEvent::Up));
}

fn drop_line(app: &App, theme: &Theme) -> Option<f32> {
    let names = app.panels.focused_waves().unwrap().last_layout().names;
    app.scene().prims.iter().find_map(|p| match p {
        Prim::Quad { rect, fill, .. }
            if *fill == theme.border_focused && rect.width() > names.width() * 2.0 =>
        {
            Some(rect.top() + rect.height() / 2.0)
        }
        _ => None,
    })
}

#[test]
fn dragging_signal_names_reorders_rows_and_keeps_them_selected() {
    let theme = Theme::one_dark();
    let (mut app, _) = loaded_app(10);
    let waves = app.panels.focused_id();
    app.handle(Command::AddVars(a_all(vec![0, 1, 2, 3, 4, 5])));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let names = row_names(&app, waves);
    let order = |ix: &[usize]| ix.iter().map(|&i| names[i].clone()).collect::<Vec<_>>();

    press_row(&mut app, 4, 0.5, Modifiers::default());
    move_row(&mut app, 4, 0.6);
    frame(&mut app, &theme);
    assert_eq!(drop_line(&app, &theme), None);
    assert!(app.scene().window_cursor.is_none());
    release(&mut app);
    assert_eq!(row_names(&app, waves), names);
    let w = app.panels.focused_waves().unwrap();
    assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [4]);

    press_row(&mut app, 4, 0.5, Modifiers::default());
    move_row(&mut app, 2, 0.5);
    move_row(&mut app, 1, 0.25);
    frame(&mut app, &theme);
    let gap_y = app.panels.focused_waves().unwrap().last_layout().row_y(1);
    assert_eq!(drop_line(&app, &theme), Some(gap_y));
    assert_eq!(
        app.scene().window_cursor,
        Some(volna_core::geometry::CursorIcon::Grabbing)
    );
    release(&mut app);
    assert_eq!(row_names(&app, waves), order(&[0, 4, 1, 2, 3, 5]));
    let w = app.panels.focused_waves().unwrap();
    assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [1]);
    assert_eq!(w.anchor, Some(1));
    assert!(w.drag.is_none());

    press_row(&mut app, 0, 0.5, Modifiers::default());
    release(&mut app);
    let ctrl = Modifiers {
        control: !cfg!(target_os = "macos"),
        platform: cfg!(target_os = "macos"),
        ..Modifiers::default()
    };
    press_row(&mut app, 3, 0.5, ctrl);
    release(&mut app);
    frame(&mut app, &theme);
    press_row(&mut app, 3, 0.5, Modifiers::default());
    move_row(&mut app, 5, 0.9);
    frame(&mut app, &theme);
    let layout = app.panels.focused_waves().unwrap().last_layout().clone();
    assert_eq!(drop_line(&app, &theme), Some(layout.row_y(6)));
    release(&mut app);
    assert_eq!(row_names(&app, waves), order(&[4, 1, 3, 5, 0, 2]));
    let w = app.panels.focused_waves().unwrap();
    assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [4, 5]);

    frame(&mut app, &theme);
    press_row(&mut app, 5, 0.5, Modifiers::default());
    move_row(&mut app, 4, 0.3);
    frame(&mut app, &theme);
    assert_eq!(drop_line(&app, &theme), None);
    release(&mut app);
    assert_eq!(row_names(&app, waves), order(&[4, 1, 3, 5, 0, 2]));
    let w = app.panels.focused_waves().unwrap();
    assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [5]);

    frame(&mut app, &theme);
    press_row(&mut app, 5, 0.5, Modifiers::default());
    move_row(&mut app, 0, 0.1);
    app.handle(Command::Action(Action::ClearSelection));
    release(&mut app);
    assert_eq!(row_names(&app, waves), order(&[4, 1, 3, 5, 0, 2]));
}

#[test]
fn dragging_rows_past_an_edge_scrolls_and_keeps_heights_with_their_rows() {
    let theme = Theme::one_dark();
    let (mut app, _) = loaded_app(10);
    let waves = app.panels.focused_id();
    volna_core::testing::add_signal_copies(&mut app, &a_all(0..8), 5);
    complete_pending(&mut app);
    frame(&mut app, &theme);
    press_row(&mut app, 0, 0.5, Modifiers::default());
    release(&mut app);
    for _ in 0..3 {
        app.handle(Command::Action(Action::IncreaseRowHeight));
    }
    frame(&mut app, &theme);
    let first = app.panels.focused_waves().unwrap().items()[0]
        .name()
        .to_owned();

    press_row(&mut app, 0, 0.5, Modifiers::default());
    let bottom = app
        .panels
        .focused_waves()
        .unwrap()
        .last_layout()
        .names
        .bottom();
    move_to(&mut app, point(40.0, bottom + 30.0));
    assert!(app.is_animating(), "an edge drag auto-scrolls");
    let start = Instant::now();
    for ms in [0, 50, 100, 150, 200] {
        app.tick(start + Duration::from_millis(ms));
        frame(&mut app, &theme);
    }
    let w = app.panels.focused_waves().unwrap();
    assert!(w.scroll_y > 0.0, "scrolled down");
    let Some(volna_core::wave::Drag::Rows { gap: Some(gap), .. }) = w.drag else {
        panic!("dragging with a gap");
    };
    assert!(gap > 20, "gap follows the scroll: {gap}");
    move_to(&mut app, point(40.0, bottom - 100.0));
    frame(&mut app, &theme);
    assert!(!app.is_animating());
    let gap = match app.panels.focused_waves().unwrap().drag {
        Some(volna_core::wave::Drag::Rows { gap: Some(gap), .. }) => gap,
        other => panic!("{other:?}"),
    };
    release(&mut app);
    let w = app.panels.focused_waves().unwrap();
    assert_eq!(w.items()[gap - 1].name(), first);
    assert_eq!(w.items()[gap - 1].height().multiple(), 4);
    assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [gap - 1]);
    assert_eq!(row_names(&app, waves).len(), 40);
}

#[test]
fn copied_rows_paste_as_duplicates_sharing_data_in_any_wave_panel() {
    use volna_core::wave::model::MenuAction;
    let (mut app, source) = loaded_app(10);
    let waves = app.panels.focused_id();
    app.handle(Command::AddVars(a_all(vec![0, 1, 2])));
    complete_pending(&mut app);
    assert_eq!(source.loads.load(SeqCst), 3);
    let names = row_names(&app, waves);
    app.handle(Command::Action(Action::PasteSignals));
    assert_eq!(row_names(&app, waves), names);

    app.panels.focused_waves_mut().unwrap().selected = [0].into();
    app.handle(Command::Action(Action::CycleFormat));
    app.handle(Command::Action(Action::IncreaseRowHeight));
    app.handle(Command::Action(Action::CopySignals));
    for _ in 0..3 {
        app.handle(Command::Action(Action::PasteSignals));
    }
    let w = app.panels.waves(waves).unwrap();
    assert_eq!(
        row_names(&app, waves),
        [
            names[0].as_str(),
            names[0].as_str(),
            names[0].as_str(),
            names[0].as_str(),
            names[1].as_str(),
            names[2].as_str()
        ]
    );
    assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [3]);
    let clock = w.signal(0).unwrap();
    for copy in w.items()[1..4].iter().map(|row| row.signal().unwrap()) {
        assert_eq!(copy.source, clock.source);
        assert_eq!(copy.format_id(), clock.format_id());
        assert_eq!(copy.height, clock.height);
        assert!(Arc::ptr_eq(
            copy.history.as_ref().unwrap(),
            clock.history.as_ref().unwrap()
        ));
    }
    assert!(
        app.take_requests().is_empty(),
        "duplicates reuse loaded data"
    );
    assert!(
        app.doc
            .copied_rows
            .iter()
            .all(|row| row.signal().unwrap().history.is_none()),
        "the clipboard does not hold trace data"
    );

    app.panels.focused_waves_mut().unwrap().selected = [1, 2].into();
    app.handle(Command::Action(Action::CopySignals));
    app.handle(Command::Action(Action::NewPanel));
    let other = app.panels.focused_id();
    assert_ne!(other, waves);
    app.handle(Command::AddVars(a_all(vec![2])));
    app.handle(Command::Action(Action::PasteSignals));
    assert_eq!(
        row_names(&app, other),
        [names[2].as_str(), names[0].as_str(), names[0].as_str()]
    );
    assert!(app.take_requests().is_empty());

    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::Action(Action::CutSignals));
    assert!(row_names(&app, other).is_empty());
    app.handle(Command::Panels(PanelsCommand::Focus(waves)));
    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::Action(Action::CutSignals));
    app.handle(Command::Panels(PanelsCommand::Focus(other)));
    app.handle(Command::Action(Action::PasteSignals));
    assert_eq!(
        row_names(&app, other),
        [
            names[0].as_str(),
            names[0].as_str(),
            names[0].as_str(),
            names[0].as_str(),
            names[1].as_str(),
            names[2].as_str()
        ]
    );
    complete_pending(&mut app);
    assert_eq!(source.loads.load(SeqCst), 6);
    assert!(
        app.panels
            .waves(other)
            .unwrap()
            .items()
            .iter()
            .all(|row| row.signal().unwrap().history.is_some())
    );

    app.handle(Command::OpenSignalMenu(other));
    let has_paste = |app: &App| {
        app.panels
            .waves(other)
            .unwrap()
            .menu
            .as_ref()
            .unwrap()
            .items()
            .any(|item| item.action == MenuAction::PasteSignals)
    };
    assert!(has_paste(&app));
    app.handle(Command::MenuSelect(other, MenuAction::PasteSignals));
    assert_eq!(row_names(&app, other).len(), 12);
    assert!(app.panels.waves(other).unwrap().menu.is_none());

    app.close_trace();
    assert!(
        app.doc.copied_rows.is_empty(),
        "the clipboard belongs to the trace"
    );
}

#[test]
fn status_reports_memory_budget_use_as_signals_load_and_unload() {
    use volna_core::app::MemoryStatus;
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut writer = vtr::Writer::create(file.path()).unwrap();
    let bus = writer
        .signal(
            vtr::SourceOptions::new("bus", None),
            vtr::SignalKind::Bits {
                width: 32,
                states: 2,
            },
            vtr::VarType::Wire,
            vtr::Direction::Output,
        )
        .unwrap();
    for time in 0..10_000u64 {
        writer.advance_time(time).unwrap();
        writer.emit_u64(bus, time * 7).unwrap();
    }
    writer.close().unwrap();

    let mut app = App::new();
    assert_eq!(app.status().memory, None, "no trace, no budget");
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    let opened = app.status().memory.expect("an open trace has a budget");
    assert_eq!(opened.limit, 512 * 1024 * 1024);
    assert!(opened.used > 0, "the resident trace is accounted");
    app.handle(Command::AddVars(a_all(vec![0])));
    complete_pending(&mut app);
    let loaded = app.status().memory.unwrap();
    assert!(loaded.used > opened.used, "{loaded:?} after {opened:?}");
    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::Action(Action::RemoveSelected));
    assert_eq!(app.status().memory.unwrap().used, opened.used);

    let mib = 1024 * 1024;
    let status = |used: u64, limit: u64| MemoryStatus { used, limit };
    assert_eq!(status(0, 512 * mib).label(), "0 / 512 MiB");
    assert_eq!(status(mib * 3 / 10, 512 * mib).label(), "0.3 / 512 MiB");
    assert_eq!(
        status(412 * mib + mib / 3, 512 * mib).label(),
        "412 / 512 MiB"
    );
    assert_eq!(status(1536 * mib, 4096 * mib).label(), "1.5 / 4 GiB");
    assert_eq!(
        status(20 * 1024 * mib, 64 * 1024 * mib).label(),
        "20 / 64 GiB"
    );
    assert!(!status(460 * mib, 512 * mib).nearly_full());
    assert!(status(461 * mib, 512 * mib).nearly_full());
    assert_eq!(status(1, 0).fraction(), 1.0);
    assert_eq!(
        status(384 * mib, 512 * mib).detail(),
        "Memory budget: 384.0 of 512 MiB used (75%) by loaded trace data. \
         Loads that would exceed the budget fail. Click to change the limits."
    );
}

#[test]
fn sidebar_models_follow_scope_selection_and_keys() {
    let (mut app, _) = loaded_app(20);
    let h = app.doc.hierarchy(TraceId::A).unwrap().clone();
    let root = h.roots().first().map(|r| TreeNode::scope(a(r)));
    assert_eq!(app.scopes.selected, root);
    assert_eq!(app.variables.scope, app.scopes.selected_scope());
    let first_rows = app.variables.rows.clone();
    assert!(!first_rows.is_empty());
    app.handle(Command::ScopesKey(Key::Down));
    let events = app.take_events();
    assert!(events.contains(&Event::RevealScopeRow(1)));
    assert_ne!(app.scopes.selected, root);
    assert_eq!(app.variables.scope, app.scopes.selected_scope());
    app.variables.set_scope(app.doc.traces(), None);
    app.handle(Command::SetFilter(h.var(0).name.to_owned()));
    assert!(
        app.variables
            .rows
            .contains(&a(volna_trace::data::Member::Var(0)))
    );
    assert!(app.variables.show_scope());
    app.handle(Command::VariablesKey(Key::Down, Modifiers::default()));
    app.handle(Command::VariablesKey(Key::Enter, Modifiers::default()));
    assert_eq!(app.panels.focused_waves().unwrap().items().len(), 1);
    app.handle(Command::VariablesKey(
        Key::Char("x".into()),
        Modifiers::default(),
    ));
    assert!(app.take_events().contains(&Event::FocusFilter));
    app.handle(Command::ExpandAllScopes(false));
    assert_eq!(app.scopes.visible.len(), h.roots().len());
    assert_eq!(
        h.scope(app.scopes.selected_scope().unwrap().item).parent,
        h.roots().first()
    );
    app.take_events();
    app.handle(Command::ScopesKey(Key::Down));
    assert_eq!(app.scopes.selected, root);
    assert_eq!(app.variables.scope, app.scopes.selected_scope());
    assert!(app.take_events().contains(&Event::RevealScopeRow(0)));
}

#[test]
fn layout_hit_regions_and_scene_cursors_agree() {
    let (mut app, _) = loaded_app(10);
    let theme = Theme::one_dark();
    volna_core::testing::add_signal_copies(&mut app, &a_all(0..4), 10);
    complete_pending(&mut app);
    frame(&mut app, &theme);
    let layout = app.panels.focused_waves().unwrap().last_layout().clone();
    assert!(layout.scrollbar.is_some(), "40 rows overflow 600 px");
    assert!(layout.max_scroll > 0.0);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Wheel {
            position: point(layout.names.left() + 10.0, layout.names.top() + 10.0),
            dx: 0.0,
            dy: -1e6,
            modifiers: Modifiers::default(),
            precise: false,
        },
    ));
    frame(&mut app, &theme);
    assert_eq!(
        app.panels.focused_waves().unwrap().scroll_y,
        app.panels.focused_waves().unwrap().last_layout().max_scroll
    );
    let split = app
        .panels
        .focused_waves()
        .unwrap()
        .last_layout()
        .names_split;
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Down {
            position: point(split.left() + 4.0, split.top() + 100.0),
            button: MouseButton::Left,
            modifiers: Modifiers::default(),
        },
    ));
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Move {
            position: point(split.left() + 64.0, split.top() + 100.0),
        },
    ));
    frame(&mut app, &theme);
    assert!(app.scene().window_cursor.is_some());
    assert!(
        (app.panels.focused_waves().unwrap().names_width - 280.0).abs() < 1.0,
        "{}",
        app.panels.focused_waves().unwrap().names_width
    );
    app.handle(Command::Pointer(app.panels.focused_id(), PointerEvent::Up));
    frame(&mut app, &theme);
    assert!(app.scene().window_cursor.is_none());
    let (mut depth, mut max_depth) = (0i32, 0);
    for p in &app.scene().prims {
        match p {
            Prim::PushClip(_) => {
                depth += 1;
                max_depth = max_depth.max(depth);
            }
            Prim::PopClip => depth -= 1,
            _ => {}
        }
    }
    assert_eq!(depth, 0);
    assert!(max_depth >= 1);
}

#[test]
fn hover_is_derived_from_the_pointer_and_only_changes_request_repaints() {
    let (mut app, _) = loaded_app(10);
    let theme = Theme::one_dark();
    app.handle(Command::AddVars(a_all(vec![0, 1])));
    complete_pending(&mut app);
    frame(&mut app, &theme);
    app.take_events();
    let layout = app.panels.focused_waves().unwrap().last_layout().clone();
    let p = point(layout.names.left() + 10.0, layout.row_y(1) + 5.0);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Move { position: p },
    ));
    assert_eq!(app.panels.focused_waves().unwrap().hover_row, Some(1));
    assert_eq!(app.take_events(), vec![Event::Changed]);
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Move {
            position: point(p.x + 1.0, p.y),
        },
    ));
    assert!(app.take_events().is_empty(), "same row: no repaint");
    app.handle(Command::Pointer(
        app.panels.focused_id(),
        PointerEvent::Leave,
    ));
    assert_eq!(app.panels.focused_waves().unwrap().hover_row, None);
    assert_eq!(app.take_events(), vec![Event::Changed]);
}

#[test]
fn debug_state_matches_the_documented_format() {
    let mut app = App::new();
    assert_eq!(
        app.debug_state(),
        "panel=1 start focused=true drag=None sidebar_w=280px scopes_frac=0.42"
    );
    app.handle(Command::Action(Action::NewPanel));
    assert_eq!(
        app.debug_state(),
        "panel=2 focused=true linked=(true,true) items=0 loaded=0 selected={} anchor=None cursor=None markers=0 viewport=(0,1000) menu=false drag=None sidebar_w=280px scopes_frac=0.42"
    );
    app.handle(Command::SetSidebarWidth(340.0));
    app.handle(Command::SetScopesFraction(0.05));
    assert!(
        app.debug_state()
            .contains("sidebar_w=340px scopes_frac=0.15")
    );
}
