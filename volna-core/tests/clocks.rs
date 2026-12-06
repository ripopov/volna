//! Declared clocks in Volna: clock rulers and their cursor chips, snapping and stepping,
//! readouts, clock rows, pipelines counted in their stream's clock (also on a Kanata
//! import), workspaces and remote loading.

#[cfg(unix)]
#[path = "../../volna-server/src/server.rs"]
mod server;

use std::sync::Arc;
use volna_core::testing::{a, a_all, complete_pending};
use volna_core::trace::TraceId;
use vtr::Recorder as _;

use volna_core::app::{Action, App, ClockCommand, Command};
use volna_core::geometry::{Modifiers, MouseButton, Point, Rect, point};
use volna_core::panels::PanelId;
use volna_core::scene::MonoMeasure;
use volna_core::wave::PointerEvent;
use volna_core::wave::model::WaveRow;
use volna_core::wave::viewport::Viewport;
use volna_core::workspace::Workspace;
use volna_core::{Instant, Theme};
use volna_trace::data::Member;
use volna_trace::data::source::Lookup;
use volna_trace::session::{OpenSpec, Session};

const BOUNDS: Rect = Rect::from_xywh(0.0, 0.0, 1200.0, 600.0);
const CORE: [(u64, u64, u64); 3] = [(400, 19772, 334), (20272, 49772, 500), (50772, 99772, 1000)];

fn core_edges() -> Vec<u64> {
    CORE.iter()
        .flat_map(|&(b, e, p)| (0..=(e - b) / p).map(move |k| b + k * p))
        .collect()
}

fn fixture() -> Arc<dyn Session> {
    use vtr::{Direction, Recorder, ScopeType, SignalKind, SourceOptions, Status, VarType};
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut w = vtr::Writer::create(file.path()).unwrap();
    let top = w
        .scope_with(SourceOptions::new("top", None), ScopeType::Module, "top")
        .unwrap();
    let clk = w
        .signal(
            SourceOptions::new("core_clk", Some(top)),
            SignalKind::Bits {
                width: 1,
                states: 2,
            },
            VarType::Wire,
            Direction::Implicit,
        )
        .unwrap();
    let core = w.clock(SourceOptions::new("core_clk", Some(top))).unwrap();
    let bus = w.clock(SourceOptions::new("bus_clk", Some(top))).unwrap();
    let pipe = w
        .scope_with(
            SourceOptions::new("pipe", Some(top)),
            ScopeType::Generic,
            "",
        )
        .unwrap();
    let insn = w
        .transactions::<()>(SourceOptions::new("insn", Some(pipe)), "PIPELINE")
        .unwrap();
    w.associate_clock(insn, core).unwrap();
    for &(b, e, p) in &CORE {
        w.clock_run(core, b, p).unwrap();
        w.clock_stop(core, e + p / 2).unwrap();
    }
    w.clock_run(bus, 1000, 2000).unwrap();
    w.clock_stop(bus, 30000).unwrap();
    w.clock_run(bus, 41000, 2000).unwrap();
    let mut changes: Vec<(u64, u64)> = Vec::new();
    for &(b, e, p) in &CORE {
        for k in 0..=(e - b) / p {
            changes.push((b + k * p, 1));
            changes.push((b + k * p + p / 2, 0));
        }
    }
    w.advance_time(0).unwrap();
    w.emit_u64(clk, 0).unwrap();
    for (t, v) in changes {
        w.advance_time(t).unwrap();
        w.emit_u64(clk, v).unwrap();
    }
    let edges = core_edges();
    let f = w.intern("F").unwrap();
    let x = w.intern("X").unwrap();
    let lane = w.intern("0").unwrap();
    for i in 0..20 {
        let tx = w.begin_at(insn, edges[i], &(), None).unwrap();
        w.embedded_stage(tx.owner(), edges[i], f, lane, Some(edges[i + 1]), vec![])
            .unwrap();
        w.embedded_stage(
            tx.owner(),
            edges[i + 1],
            x,
            lane,
            Some(edges[i + 3]),
            vec![],
        )
        .unwrap();
        w.end_at(tx, edges[i + 3], Status::Ok).unwrap();
    }
    w.advance_time(101_000).unwrap();
    w.close().unwrap();
    OpenSpec::Path(file.path().into()).open().unwrap()
}

fn open_pipeline(app: &App, member: Member) -> Command {
    let member = a(member);
    let track = app
        .doc
        .hierarchy(member.trace)
        .unwrap()
        .member_track(member.item)
        .unwrap();
    Command::OpenPipeline {
        track: member.with(track),
    }
}

fn frame(app: &mut App, id: PanelId, theme: &Theme) {
    app.layout_panel(id, BOUNDS, theme, 1.0, &mut MonoMeasure)
        .unwrap();
    app.render_panel(id, theme, &mut MonoMeasure);
}

fn scope(session: &dyn Session, path: &[&str]) -> usize {
    match session.hierarchy().find_scope(path) {
        Lookup::Found(id) => id,
        other => panic!("{other:?}"),
    }
}

fn waves() -> (App, Arc<dyn Session>, PanelId) {
    let session = fixture();
    let mut app = App::new();
    app.set_session(session.clone());
    app.handle(Command::AddVars(a_all(vec![0])));
    complete_pending(&mut app);
    let panel = app.panels.focused_id();
    assert!(
        app.doc.clocks.iter().all(|c| c.timeline().is_some()),
        "clocks load with the trace"
    );
    (app, session, panel)
}

fn waves_x(app: &App, panel: PanelId, t: f64) -> f32 {
    let w = app.panels.waves(panel).unwrap();
    let layout = w.last_layout();
    layout.waves.left() + w.viewport(&app.doc).x_of(t, layout.wave_width_f64()) as f32
}

fn click(app: &mut App, panel: PanelId, at: Point) {
    let down = PointerEvent::Down {
        position: at,
        button: MouseButton::Left,
        modifiers: Modifiers::default(),
    };
    app.handle(Command::Pointer(panel, down));
    app.handle(Command::Pointer(panel, PointerEvent::Up));
}

#[test]
fn clocks_load_with_the_trace_and_rulers_tick_edges_labels_and_speed_flags() {
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    let core = app.doc.clocks.find(&a("top.core_clk".to_owned())).unwrap();
    let edges = core_edges();
    assert_eq!(core.timeline().unwrap().edge_count(), edges.len() as u64);
    let bus = app
        .doc
        .clocks
        .find(&a("top.bus_clk".to_owned()))
        .unwrap()
        .timeline()
        .unwrap()
        .clone();
    assert_eq!(bus.stretches().len(), 2);
    frame(&mut app, panel, &theme);
    assert_eq!(
        app.panels
            .waves(panel)
            .unwrap()
            .last_layout()
            .rulers
            .height(),
        0.0
    );
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.core_clk".into(),
    ))));
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.bus_clk".into()
    ))));
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 60_000.0,
    });
    frame(&mut app, panel, &theme);
    let layout = app.panels.waves(panel).unwrap().last_layout().clone();
    assert_eq!(layout.rulers.height(), 2.0 * 16.0 * theme.zoom);
    assert_eq!(layout.marker_lane.band.height(), 0.0);
    assert_eq!(layout.names.top(), layout.rulers.bottom());
    let texts: Vec<String> = app.scene().texts().map(str::to_owned).collect();
    for want in ["core_clk", "bus_clk", "→ 2.00 GHz"] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    let labels: Vec<i64> = texts.iter().filter_map(|t| t.parse().ok()).collect();
    assert!(
        labels.contains(&0) && labels.contains(&40) && labels.contains(&60),
        "{labels:?}"
    );
    let hatch = app.scene().prims.iter().any(
        |p| matches!(p, volna_core::scene::Prim::Lines { color, .. } if *color == theme.wave_dense),
    );
    assert!(hatch);
}

#[test]
fn each_ruler_has_a_cursor_chip_with_its_cycle_and_go_to_counts_the_selected_clock() {
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.core_clk".into(),
    ))));
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.bus_clk".into()
    ))));
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 10_000.0,
    });
    let edges = core_edges();
    app.doc.shared.cursor = Some(edges[12] + 167);
    frame(&mut app, panel, &theme);
    let texts: Vec<String> = app.scene().texts().map(str::to_owned).collect();
    assert!(texts.iter().any(|t| t == "4.575 ns"), "{texts:?}");
    assert!(
        texts.iter().any(|t| t == "12 + 0.50"),
        "core chip: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "1 + 0.79"), "bus chip: {texts:?}");
    app.handle(Command::Clocks(ClockCommand::GoToCycle(100)));
    assert_eq!(app.doc.shared.cursor, Some(edges[100]));
    app.handle(Command::Clocks(ClockCommand::GoToCycle(1_000_000)));
    assert_eq!(
        app.doc.shared.cursor,
        Some(edges[100]),
        "a missing cycle leaves the cursor"
    );
    app.handle(Command::Clocks(ClockCommand::Select(a(
        "top.bus_clk".into()
    ))));
    app.handle(Command::Clocks(ClockCommand::GoToCycle(10)));
    assert_eq!(app.doc.shared.cursor, Some(1000 + 10 * 2000));
    app.handle(Command::Clocks(ClockCommand::Select(a(
        "top.core_clk".into()
    ))));
    app.doc.shared.cursor = Some(edges[100]);
    app.handle(Command::Action(Action::ToggleCycleOrigin));
    app.doc.shared.cursor = Some(edges[103]);
    app.doc.shared.viewport.set(Viewport {
        start: edges[99] as f64,
        end: edges[106] as f64,
    });
    frame(&mut app, panel, &theme);
    assert!(
        app.scene().texts().any(|t| t == "3"),
        "{:?}",
        app.scene().texts().collect::<Vec<_>>()
    );
    app.handle(Command::Clocks(ClockCommand::GoToCycle(-100)));
    assert_eq!(app.doc.shared.cursor, Some(edges[0]));
}

#[test]
fn ruler_value_cells_show_cursor_frequency_and_cycles_even_outside_the_view() {
    use volna_core::scene::{FontRole, Prim};

    let (mut app, _, panel) = waves();
    for name in ["top.core_clk", "top.bus_clk"] {
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(name.into()))));
    }
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 10_000.0,
    });
    for theme in [Theme::one_dark(), Theme::volna(false).zoomed(1.5)] {
        for width in [1200.0, 360.0] {
            for (cursor, expected) in [
                (None, ["–", "–"]),
                (Some(0), ["–", "–"]),
                (Some(4575), ["2.99 GHz · #12", "500.00 MHz · #1"]),
                (Some(20272), ["2.00 GHz · #59", "500.00 MHz · #9"]),
                (Some(35000), ["2.00 GHz · #88", "stopped · #14"]),
            ] {
                app.doc.shared.cursor = cursor;
                app.layout_panel(
                    panel,
                    Rect::from_xywh(25.0, 0.0, width, 600.0),
                    &theme,
                    1.0,
                    &mut MonoMeasure,
                )
                .unwrap();
                let layout = app.panels.waves(panel).unwrap().last_layout().clone();
                let scene = app.render_panel(panel, &theme, &mut MonoMeasure);
                let mut clips = Vec::new();
                let mut readouts = Vec::new();
                for prim in &scene.prims {
                    match prim {
                        Prim::PushClip(rect) => clips.push(*rect),
                        Prim::PopClip => {
                            clips.pop();
                        }
                        Prim::Text {
                            origin, text, font, ..
                        } if origin.x == layout.values.left() + 8.0 * theme.zoom
                            && origin.y >= layout.rulers.top()
                            && origin.y < layout.rulers.bottom() =>
                        {
                            assert_eq!(*font, FontRole::Mono);
                            let clip = clips.last().unwrap();
                            assert_eq!(clip.left(), layout.values.left());
                            assert_eq!(clip.right(), layout.values.right());
                            assert_eq!(clip.top(), origin.y);
                            readouts.push(text.as_str());
                        }
                        _ => {}
                    }
                }
                assert_eq!(readouts, expected, "cursor {cursor:?}, width {width}");
            }
        }
    }
}

#[test]
fn ruler_labels_use_separate_scope_and_name_cells() {
    use volna_core::scene::{FontRole, Prim, TextMeasure};
    use vtr::{ScopeType, SourceOptions};

    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut w = vtr::Writer::create(file.path()).unwrap();
    let top = w
        .scope_with(SourceOptions::new("soc", None), ScopeType::Module, "soc")
        .unwrap();
    let domain = "a_long_clock_domain_name_時鐘";
    let nested = w
        .scope_with(
            SourceOptions::new(domain, Some(top)),
            ScopeType::Generic,
            "",
        )
        .unwrap();
    for options in [
        SourceOptions::new("root_clk", None),
        SourceOptions::new("nested_clk", Some(nested)),
    ] {
        let clock = w.clock(options).unwrap();
        w.clock_run(clock, 0, 100).unwrap();
        w.clock_stop(clock, 1000).unwrap();
    }
    w.advance_time(1000).unwrap();
    w.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    complete_pending(&mut app);
    app.handle(Command::AddClockRulers(a_all([
        Member::Generator(0),
        Member::Generator(1),
    ])));
    let panel = app.panels.focused_id();
    for theme in [Theme::one_dark(), Theme::volna(false).zoomed(1.5)] {
        for (width, scopes_width) in [
            (1600.0 * theme.zoom, 400.0),
            (1200.0, 100.0),
            (1200.0, 20.0),
            (360.0, 100.0),
        ] {
            app.panels
                .waves_mut(panel)
                .unwrap()
                .scope
                .resize(scopes_width);
            app.layout_panel(
                panel,
                Rect::from_xywh(25.0, 0.0, width, 600.0),
                &theme,
                1.0,
                &mut MonoMeasure,
            )
            .unwrap();
            let layout = app.panels.waves(panel).unwrap().last_layout().clone();
            let scene = app.render_panel(panel, &theme, &mut MonoMeasure);
            let mut clips = Vec::new();
            let mut names = Vec::new();
            let mut scopes = Vec::new();
            for prim in &scene.prims {
                match prim {
                    Prim::PushClip(rect) => clips.push(*rect),
                    Prim::PopClip => {
                        clips.pop();
                    }
                    Prim::Text {
                        origin,
                        text,
                        font,
                        size,
                        ..
                    } if origin.y >= layout.rulers.top() && origin.y < layout.rulers.bottom() => {
                        let clip = clips.last().unwrap();
                        if clip.left() == layout.names.left()
                            && clip.width() == layout.names.width()
                        {
                            assert_eq!(*font, FontRole::Mono);
                            assert_eq!(origin.x, layout.names.left() + 12.0 * theme.zoom);
                            names.push(text.as_str());
                        } else if clip.left() == layout.scopes.left()
                            && clip.width() == layout.scopes.width()
                        {
                            assert_eq!(*font, FontRole::Ui);
                            assert_eq!(origin.y, layout.rulers.top() + 16.0 * theme.zoom);
                            let right = origin.x + MonoMeasure.text_width(text, *font, *size);
                            assert!(
                                (right - (layout.scopes.right() - 8.0 * theme.zoom)).abs() < 0.01
                            );
                            assert!(origin.x >= clip.left() + 8.0 * theme.zoom);
                            scopes.push(text.as_str());
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(names, ["root_clk", "nested_clk"]);
            if layout.scopes.width() < 72.0 * theme.zoom {
                assert!(scopes.is_empty());
                let swatches = scene.prims.iter().filter(|prim| matches!(prim,
                    Prim::Quad { rect, .. } if rect.left() >= layout.scopes.left()
                        && rect.right() < layout.scopes.right()
                        && rect.width() == 2.0 * theme.zoom
                        && rect.top() >= layout.rulers.top() && rect.bottom() <= layout.rulers.bottom()
                )).count();
                assert_eq!(swatches, 1, "only the scoped clock has a band");
                app.handle(Command::Pointer(
                    panel,
                    PointerEvent::Move {
                        position: point(
                            layout.scopes.left() + 10.0 * theme.zoom,
                            layout.rulers.top() + 24.0 * theme.zoom,
                        ),
                    },
                ));
                assert!(
                    app.render_panel(panel, &theme, &mut MonoMeasure)
                        .texts()
                        .any(|text| text == format!("soc.{domain}"))
                );
                continue;
            }
            assert_eq!(scopes.len(), 1, "root clocks have no scope label");
            let scope = scopes[0];
            if scopes_width == 400.0 {
                assert_eq!(scope, format!("soc.{domain}"));
            } else {
                assert!(scope.starts_with('…'));
                assert!(scope.ends_with("時鐘"));
            }
        }
    }
}

fn assert_selected_rulers(app: &mut App, panel: PanelId, theme: &Theme, expected: &[usize]) {
    use volna_core::scene::Prim;

    frame(app, panel, theme);
    let rulers = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .nav()
        .unwrap()
        .clocks()
        .rulers(&app.doc.clocks);
    let row_h = 16.0 * theme.zoom;
    let top = match &app.panels.get(panel).unwrap().kind {
        volna_core::panels::PanelKind::Waves(w) => w.last_layout().rulers.top(),
        volna_core::panels::PanelKind::Pipeline(p) => p.last_layout().rulers.top(),
        _ => unreachable!(),
    };
    let selected: Vec<usize> = app
        .scene()
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Quad { rect, fill, .. }
                if *fill == theme.selection.bg
                    && rect.top() >= top
                    && rect.top() < top + rulers.len() as f32 * row_h =>
            {
                Some(((rect.top() - top) / row_h).round() as usize)
            }
            _ => None,
        })
        .collect();
    assert_eq!(selected, expected);
}

#[test]
fn ruler_selection_follows_clicks_and_clears_when_selecting_signal_rows() {
    for theme in [Theme::one_dark(), Theme::volna(false).zoomed(1.5)] {
        let (mut app, _, panel) = waves();
        for name in ["top.core_clk", "top.bus_clk"] {
            app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(name.into()))));
        }
        assert_selected_rulers(&mut app, panel, &theme, &[]);
        app.handle(Command::Clocks(ClockCommand::Select(a(
            "top.bus_clk".into()
        ))));
        assert_selected_rulers(&mut app, panel, &theme, &[]);
        let layout = app.panels.waves(panel).unwrap().last_layout().clone();
        let row_h = layout.rulers.height() / 2.0;
        let core = point(
            layout.names.left() + 30.0 * theme.zoom,
            layout.rulers.top() + row_h / 2.0,
        );
        let bus = point(
            layout.values.left() + layout.values.width() / 2.0,
            core.y + row_h,
        );
        let signal = point(core.x, layout.row_y(0) + layout.row_height(0) / 2.0);
        for at in [core, bus, point(layout.waves.left() + 50.0, core.y)] {
            click(&mut app, panel, at);
            let index = usize::from(at.y == bus.y);
            assert_selected_rulers(&mut app, panel, &theme, &[index]);
            let w = app.panels.waves(panel).unwrap();
            assert!(w.selected.is_empty());
            assert!(w.anchor.is_none());
            let active = w.nav.clocks().selected.clone();

            click(&mut app, panel, signal);
            assert_selected_rulers(&mut app, panel, &theme, &[]);
            let w = app.panels.waves(panel).unwrap();
            assert_eq!(w.selected.iter().copied().collect::<Vec<_>>(), [0]);
            assert_eq!(
                w.nav.clocks().selected,
                active,
                "navigation keeps its clock"
            );
        }
        for action in [
            Action::ClearSelection,
            Action::SelectAll,
            Action::MoveSelectionDown,
        ] {
            click(&mut app, panel, bus);
            app.handle(Command::Action(action));
            assert_selected_rulers(&mut app, panel, &theme, &[]);
        }
        click(&mut app, panel, bus);
        app.handle(Command::Pointer(
            panel,
            PointerEvent::Down {
                position: bus,
                button: MouseButton::Left,
                modifiers: Modifiers {
                    platform: cfg!(target_os = "macos"),
                    control: !cfg!(target_os = "macos"),
                    ..Modifiers::default()
                },
            },
        ));
        app.handle(Command::Pointer(panel, PointerEvent::Up));
        assert_selected_rulers(&mut app, panel, &theme, &[]);

        click(&mut app, panel, bus);
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
            "top.bus_clk".into()
        ))));
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
            "top.bus_clk".into()
        ))));
        assert_selected_rulers(&mut app, panel, &theme, &[]);
    }
}

#[test]
fn pipeline_ruler_selection_clears_when_selecting_transactions() {
    let (mut app, session, _) = waves();
    let pipe = scope(session.as_ref(), &["top", "pipe"]);
    let generator = session
        .hierarchy()
        .scope(pipe)
        .generators
        .iter()
        .next()
        .unwrap();
    app.handle(open_pipeline(&app, Member::Generator(generator)));
    complete_pending(&mut app);
    let panel = app.panels.focused_id();
    let theme = Theme::one_dark();
    app.handle(Command::PipelineActivity(
        panel,
        volna_core::pipeline::ActivityCommand::Toggle,
    ));
    assert_selected_rulers(&mut app, panel, &theme, &[]);
    let layout = app.panels.pipeline(panel).unwrap().last_layout().clone();
    let ruler = point(
        layout.labels.left() + 40.0,
        layout.rulers.top() + layout.rulers.height() / 2.0,
    );
    let row = point(
        layout.labels.left() + 40.0,
        layout.row_y(0) + layout.rows.row_px / 2.0,
    );
    click(&mut app, panel, row);
    assert!(
        app.panels
            .pipeline(panel)
            .unwrap()
            .selected_row(&app.doc)
            .is_some()
    );
    click(&mut app, panel, ruler);
    assert_selected_rulers(&mut app, panel, &theme, &[0]);
    assert!(
        app.panels
            .pipeline(panel)
            .unwrap()
            .selected_row(&app.doc)
            .is_none()
    );
    click(&mut app, panel, row);
    assert_selected_rulers(&mut app, panel, &theme, &[]);
    click(&mut app, panel, ruler);
    app.handle(Command::Action(Action::ClearSelection));
    assert_selected_rulers(&mut app, panel, &theme, &[]);
}

#[test]
fn clicks_snap_to_the_selected_clock_and_brackets_step_cycles() {
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.core_clk".into(),
    ))));
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.bus_clk".into()
    ))));
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 20_000.0,
    });
    frame(&mut app, panel, &theme);
    let edges = core_edges();
    let layout = app.panels.waves(panel).unwrap().last_layout().clone();
    let bus_row = point(
        waves_x(&app, panel, 5050.0),
        layout.rulers.top() + 1.5 * 16.0 * theme.zoom,
    );
    click(&mut app, panel, bus_row);
    assert_eq!(app.doc.shared.cursor, Some(5000));
    assert_eq!(
        app.panels
            .waves(panel)
            .unwrap()
            .nav
            .clocks()
            .selected
            .as_ref()
            .map(|k| k.item.as_str()),
        Some("top.bus_clk")
    );
    app.handle(Command::Clocks(ClockCommand::Select(a(
        "top.core_clk".into()
    ))));
    frame(&mut app, panel, &theme);
    let header = app.panels.waves(panel).unwrap().last_layout().header;
    let x = waves_x(&app, panel, edges[7] as f64 + 30.0);
    click(&mut app, panel, point(x, header.top() + 5.0));
    assert_eq!(app.doc.shared.cursor, Some(edges[7]));
    app.handle(Command::Action(Action::NextCycle));
    assert_eq!(app.doc.shared.cursor, Some(edges[8]));
    app.handle(Command::Action(Action::PrevCycle));
    app.handle(Command::Action(Action::PrevCycle));
    assert_eq!(app.doc.shared.cursor, Some(edges[6]));
    app.doc.shared.cursor = Some(19772);
    app.handle(Command::Action(Action::NextCycle));
    assert_eq!(app.doc.shared.cursor, Some(20272));
}

#[test]
fn the_status_bar_reads_cycles_and_the_reference_to_cursor_measure() {
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.core_clk".into(),
    ))));
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.bus_clk".into()
    ))));
    frame(&mut app, panel, &theme);
    let edges = core_edges();
    app.doc.shared.cursor = Some(edges[10]);
    app.handle(Command::Action(Action::AddOrRenameMarker));
    app.doc.shared.cursor = Some(edges[50] + 167);
    assert_eq!(app.status().measure, None);
    app.doc.shared.cursor = Some(edges[10]);
    app.handle(Command::Action(Action::SetReference));
    app.doc.shared.cursor = Some(edges[50] + 167);
    let s = app.status();
    assert_eq!(s.clocks, ["core_clk 50 + 0.50", "bus_clk 8 + 0.13"]);
    assert_eq!(
        s.measure.as_deref(),
        Some("R → cursor 13.53 ns · 40.5 core_clk · 6.8 bus_clk")
    );
    app.doc.shared.cursor = Some(edges[50]);
    let s = app.status();
    assert!(s.measure.unwrap().contains(" · 40 core_clk · "));
    app.doc.shared.cursor = Some(edges[4]);
    let s = app.status();
    assert!(s.measure.unwrap().starts_with("R → cursor −"));
    app.handle(Command::Action(Action::AddOrRenameMarker));
    assert!(app.status().measure.unwrap().contains(" · −6 core_clk · "));
}

#[test]
fn a_clock_row_draws_from_stretches_and_survives_a_workspace() {
    let (mut app, session, panel) = waves();
    let theme = Theme::one_dark();
    let bus = match session.hierarchy().find_generator(&["top", "bus_clk"]) {
        Lookup::Found(id) => id,
        other => panic!("{other:?}"),
    };
    app.handle(Command::AddToWaves(a_all(vec![Member::Generator(bus)])));
    let w = app.panels.waves(panel).unwrap();
    assert_eq!(w.items().len(), 2);
    assert_eq!(w.items()[1].clock().unwrap().key.item, "top.bus_clk");
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 60_000.0,
    });
    app.doc.shared.cursor = Some(3500);
    frame(&mut app, panel, &theme);
    assert!(app.scene().texts().any(|t| t == "bus_clk"));
    assert!(
        app.scene().texts().any(|t| t == "1 + 0.25"),
        "value column shows the cycle"
    );
    app.handle(Command::Action(Action::MoveSelectionDown));
    app.handle(Command::Action(Action::NextEdge));
    assert_eq!(app.doc.shared.cursor, Some(5000));
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.bus_clk".into()
    ))));
    app.handle(Command::Clocks(ClockCommand::Select(a(
        "top.bus_clk".into()
    ))));
    app.handle(Command::Action(Action::ToggleCycleOrigin));
    frame(&mut app, panel, &theme);
    let layout = app.panels.waves(panel).unwrap().last_layout();
    let ruler = point(
        layout.names.left() + 40.0,
        layout.rulers.top() + 8.0 * theme.zoom,
    );
    click(&mut app, panel, ruler);
    assert_selected_rulers(&mut app, panel, &theme, &[0]);
    let saved = Workspace::capture(&app, volna_core::testing::paths("trace.vtr"), None).unwrap();
    let json = serde_json::to_value(&saved).unwrap();
    let panel_json = &json["panels"][0];
    assert_eq!(
        panel_json["rows"][1],
        serde_json::json!({"type": "clock", "clock": "top.bus_clk"})
    );
    assert_eq!(
        panel_json["clocks"],
        serde_json::json!({
            "rulers": [["A", "top.bus_clk"]],
            "selected": ["A", "top.bus_clk"],
            "origin": 5000
        })
    );
    let mut restored = App::new();
    restored.set_session(session.clone());
    complete_pending(&mut restored);
    let plan = Workspace::parse(&saved.to_bytes().unwrap())
        .unwrap()
        .prepare(
            &restored,
            "file:///tmp/trace.vtr",
            "file:///tmp/trace.vtr.volna.json",
        )
        .unwrap();
    assert!(
        plan.report().notices.is_empty(),
        "{:?}",
        plan.report().notices
    );
    plan.commit(&mut restored).unwrap();
    let w = restored.panels.waves(panel).unwrap();
    assert!(matches!(&w.items()[1].row, WaveRow::Clock(c) if c.key.item == "top.bus_clk"));
    assert_eq!(
        w.nav.clocks(),
        app.panels.waves(panel).unwrap().nav.clocks()
    );
    assert_selected_rulers(&mut restored, panel, &theme, &[]);
}

#[test]
fn a_pipeline_counts_in_its_stream_clock_and_its_clock_becomes_the_default_ruler() {
    let (mut app, session, waves) = waves();
    let theme = Theme::one_dark();
    let pipe = scope(session.as_ref(), &["top", "pipe"]);
    app.handle(open_pipeline(
        &app,
        Member::Generator(
            session
                .hierarchy()
                .scope(pipe)
                .generators
                .iter()
                .next()
                .unwrap(),
        ),
    ));
    complete_pending(&mut app);
    let pipeline = app.panels.focused_id();
    assert_ne!(pipeline, waves);
    app.handle(Command::PipelineActivity(
        pipeline,
        volna_core::pipeline::ActivityCommand::Toggle,
    ));
    let p = app.panels.pipeline(pipeline).unwrap();
    assert_eq!(p.clock(&app.doc).unwrap().path, "top.core_clk");
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 8000.0,
    });
    frame(&mut app, pipeline, &theme);
    frame(&mut app, waves, &theme);
    assert_eq!(
        app.panels
            .waves(waves)
            .unwrap()
            .last_layout()
            .rulers
            .height(),
        16.0 * theme.zoom
    );
    frame(&mut app, pipeline, &theme);
    let layout = app.panels.pipeline(pipeline).unwrap().last_layout().clone();
    let edges = core_edges();
    let viewport = app
        .panels
        .pipeline(pipeline)
        .unwrap()
        .nav
        .viewport(&app.doc);
    let x = layout.cells.left()
        + viewport.x_of(edges[5] as f64 + 200.0, layout.cells_width_f64()) as f32;
    click(
        &mut app,
        pipeline,
        point(x, layout.row_y(3) + layout.rows.row_px / 2.0),
    );
    assert_eq!(app.doc.shared.cursor, Some(edges[5]));
    let y = layout.row_y(3) + layout.rows.row_px / 2.0;
    let stage_x = layout.cells.left()
        + viewport.x_of(edges[4] as f64 + 100.0, layout.cells_width_f64()) as f32;
    app.handle(Command::Pointer(
        pipeline,
        PointerEvent::Move {
            position: point(stage_x, y),
        },
    ));
    let hover = app.status().hover.unwrap();
    assert!(hover.contains("X cycles 4–6 (2 cycles)"), "{hover}");
}

#[test]
fn a_kanata_import_counts_its_pipeline_in_the_cycle_clock() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("t.kanata");
    std::fs::write(
        &log,
        "Kanata\t0004\nC=\t100\nI\t0\t0\t0\nS\t0\t0\tF\nC\t1\nE\t0\t0\tF\nS\t0\t0\tX\nI\t1\t1\t0\nS\t1\t0\tF\nC\t2\nE\t0\t0\tX\nR\t0\t0\t0\nE\t1\t0\tF\nS\t1\t0\tX\nC\t3\nE\t1\t0\tX\nR\t1\t1\t0\n",
    )
    .unwrap();
    let out = dir.path().join("t.vtr");
    let mut w = vtr::Writer::create(&out).unwrap();
    vtr_convert::kanata::convert_kanata(log.to_str().unwrap(), &mut w, &Default::default())
        .unwrap();
    w.close().unwrap();
    let session = OpenSpec::Path(out).open().unwrap();
    let mut app = App::new();
    app.set_session(session.clone());
    complete_pending(&mut app);
    let clock = app
        .doc
        .clocks
        .find(&a("cpu.cycle".to_owned()))
        .unwrap()
        .timeline()
        .unwrap()
        .clone();
    assert_eq!(
        (clock.stretches()[0].begin, clock.stretches()[0].period),
        (100, 1)
    );
    let thread = match session.hierarchy().find_generator(&["cpu", "thread0"]) {
        Lookup::Found(id) => id,
        other => panic!("{other:?}"),
    };
    app.handle(open_pipeline(&app, Member::Generator(thread)));
    complete_pending(&mut app);
    let pipeline = app.panels.focused_id();
    app.handle(Command::PipelineActivity(
        pipeline,
        volna_core::pipeline::ActivityCommand::Toggle,
    ));
    let theme = Theme::one_dark();
    frame(&mut app, pipeline, &theme);
    let p = app.panels.pipeline(pipeline).unwrap();
    assert_eq!(p.last_layout().rulers.height(), 16.0 * theme.zoom);
    assert!(app.scene().texts().any(|t| t == "cycle"));
    let layout = p.last_layout().clone();
    let y = layout.row_y(0) + layout.rows.row_px / 2.0;
    let viewport = p.nav.viewport(&app.doc);
    let x = layout.cells.left() + viewport.x_of(101.5, layout.cells_width_f64()) as f32;
    app.handle(Command::Pointer(
        pipeline,
        PointerEvent::Move {
            position: point(x, y),
        },
    ));
    assert!(
        app.status()
            .hover
            .unwrap()
            .contains("X cycles 1–3 (2 cycles)")
    );
    click(&mut app, pipeline, point(x, y));
    assert_eq!(app.doc.shared.cursor, Some(101));
    let _ = Instant::now();
}

#[cfg(unix)]
#[test]
fn clocks_load_through_the_remote_protocol_like_any_track() {
    use std::os::unix::net::UnixStream;
    use volna_core::remote::ClientStep;
    use volna_core::remote::client::RemoteClient;
    use volna_trace::remote::memory::MemoryBudget;
    use volna_trace::remote::transport::{read_packet, write_packet};
    let local = OpenSpec::Bytes {
        name: "feature_showcase.vtr".into(),
        bytes: include_bytes!("../../volna/examples/feature_showcase.vtr").to_vec(),
    }
    .open()
    .unwrap();
    let (client_end, server_end) = UnixStream::pair().unwrap();
    for socket in [&client_end, &server_end] {
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        socket
            .set_write_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
    }
    let served = local.clone();
    let server = std::thread::spawn(move || {
        let input = server_end.try_clone().unwrap();
        server::serve(input, server_end, 7, move || Ok(served), || Ok(()))
    });
    let mut app = App::new();
    let budget = MemoryBudget::new(256 << 20);
    let mut stream = client_end;
    let mut drive = |app: &mut App, client: &mut RemoteClient| loop {
        let Some(command) = client.take_command().unwrap() else {
            return;
        };
        write_packet(&mut stream, &command).unwrap();
        loop {
            let packet = read_packet(&mut stream).unwrap().unwrap();
            let mut step = client.accept(packet).unwrap();
            let done = loop {
                match step {
                    ClientStep::Yield => step = client.step().unwrap(),
                    ClientStep::Ack(ack) => {
                        write_packet(&mut stream, &ack).unwrap();
                        break false;
                    }
                    ClientStep::Complete { ack, result } => {
                        write_packet(&mut stream, &ack).unwrap();
                        let opened = matches!(&result, volna_core::LoadResult::Opened { .. });
                        app.deliver(result);
                        if opened {
                            for request in app.take_requests() {
                                if request.remote_id().is_some() {
                                    client.submit(request).map_err(|_| "rejected").unwrap();
                                } else {
                                    app.deliver(request.perform());
                                }
                            }
                        }
                        break true;
                    }
                }
            };
            if done {
                break;
            }
        }
    };
    app.handle(Command::Open(OpenSpec::Remote {
        name: "remote.vtr".into(),
        limits: Default::default(),
    }));
    let Some(volna_core::LoadRequest::Open {
        trace, generation, ..
    }) = app.take_requests().pop()
    else {
        panic!("open request");
    };
    let mut client = RemoteClient::new(trace, generation, 64 << 20, budget).unwrap();
    drive(&mut app, &mut client);
    assert!(
        app.doc
            .session(TraceId::A)
            .is_some_and(|s| s.remote_id() == Some(7))
    );
    for (path, first_edges) in [
        ("soc.cpu.thread0.instructions", [8, 16, 24]),
        ("soc.cpu.thread0.speculative", [4, 12, 20]),
        ("soc.dma.memory_bus.read", [8, 20, 32]),
    ] {
        let track = local
            .tracks()
            .iter()
            .find(|t| t.path.join(".") == path)
            .unwrap()
            .id;
        let clock = app.doc.clocks.linked(a(track)).unwrap().timeline().unwrap();
        assert_eq!(
            clock.edges_in((0, first_edges[2])).collect::<Vec<_>>(),
            first_edges
        );
    }
    write_packet(
        &mut stream,
        &volna_trace::remote::transport::Packet {
            session: 7,
            request: u64::MAX,
            sequence: 0,
            body: volna_trace::remote::transport::Body::Command(
                volna_trace::remote::transport::Command::Close,
            ),
        },
    )
    .unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn added_lanes_share_rulers_without_changing_clock_navigation() {
    use volna_core::trace::Traced;
    use vtr::SourceOptions;

    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = vtr::Writer::create(file.path()).unwrap();
    let clock = writer.clock(SourceOptions::new("clk", None)).unwrap();
    for name in ["first", "second", "unclocked"] {
        let generator = writer
            .transactions::<()>(SourceOptions::new(name, None), "TX")
            .unwrap();
        if name != "unclocked" {
            writer.associate_clock(generator, clock).unwrap();
        }
        let tx = writer.begin_at(generator, 0, &(), None).unwrap();
        writer.end_at(tx, 10, vtr::Status::Ok).unwrap();
    }
    writer.clock_run(clock, 0, 2).unwrap();
    writer.advance_time(20).unwrap();
    writer.close().unwrap();

    let mut app = App::new();
    app.handle(Command::Open(OpenSpec::Path(file.path().into())));
    complete_pending(&mut app);
    app.handle(Command::AddTrace(OpenSpec::Path(file.path().into())));
    complete_pending(&mut app);
    let traces = [TraceId::A, TraceId::from_letter('B').unwrap()];
    let members = |name: &str| {
        traces
            .iter()
            .map(|&trace| {
                let Lookup::Found(id) = app.doc.hierarchy(trace).unwrap().find_generator(&[name])
                else {
                    panic!("missing generator {name}");
                };
                Traced::new(trace, Member::Generator(id))
            })
            .collect::<Vec<_>>()
    };
    let unclocked = members("unclocked");
    let first = members("first");
    let second = members("second");
    app.handle(Command::AddToWaves(unclocked));
    let panel = app.panels.focused_id();
    assert!(app.panels.waves(panel).unwrap().nav.clocks().is_default());
    let keys: Vec<_> = traces
        .iter()
        .map(|&trace| Traced::new(trace, "clk".to_owned()))
        .collect();
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(keys[1].clone())));
    app.handle(Command::Clocks(ClockCommand::Select(keys[1].clone())));
    app.doc.shared.cursor = Some(6);
    app.handle(Command::Action(Action::ToggleCycleOrigin));
    let before = app.panels.waves(panel).unwrap().nav.clocks().clone();

    app.handle(Command::AddToWaves(
        first.into_iter().chain(second).collect(),
    ));
    let after = app.panels.waves(panel).unwrap().nav.clocks().clone();
    assert_eq!(after.rulers, Some(vec![keys[1].clone(), keys[0].clone()]));
    assert_eq!(after.selected, before.selected);
    assert_eq!(after.origin, Some(6));
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 6);

    app.handle(Command::Undo);
    assert_eq!(app.panels.waves(panel).unwrap().nav.clocks(), &before);
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 2);
    app.handle(Command::Redo);
    assert_eq!(app.panels.waves(panel).unwrap().nav.clocks(), &after);
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 6);
}

#[test]
fn reselecting_a_lane_respects_hidden_rulers_and_removal_keeps_them() {
    let (mut app, session, panel) = waves();
    let Lookup::Found(id) = session.hierarchy().find_generator(&["top", "pipe", "insn"]) else {
        panic!("missing pipeline generator");
    };
    let member = a(Member::Generator(id));
    let key = a("top.core_clk".to_owned());
    app.handle(Command::AddToWaves(vec![member]));
    assert_eq!(
        app.panels.waves(panel).unwrap().nav.clocks().rulers,
        Some(vec![key.clone()])
    );
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(key.clone())));
    app.handle(Command::AddToWaves(vec![member]));
    assert_eq!(
        app.panels.waves(panel).unwrap().nav.clocks().rulers,
        Some(vec![])
    );
    app.handle(Command::Undo);
    assert_eq!(
        app.panels.waves(panel).unwrap().nav.clocks().rulers,
        Some(vec![key.clone()]),
        "reselecting the lane creates no undo step"
    );
    app.handle(Command::Action(Action::RemoveSelected));
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 1);
    assert_eq!(
        app.panels.waves(panel).unwrap().nav.clocks().rulers,
        Some(vec![key])
    );
}

#[test]
fn grouped_and_pasted_lanes_add_rulers_in_the_same_undo_step() {
    let (mut app, session, panel) = waves();
    let before = app.panels.waves(panel).unwrap().nav.clocks().clone();
    app.handle(Command::AddScopeAsGroup {
        scope: a(scope(session.as_ref(), &["top", "pipe"])),
        recursive: true,
    });
    let after = app.panels.waves(panel).unwrap().nav.clocks().clone();
    assert_eq!(after.rulers, Some(vec![a("top.core_clk".to_owned())]));
    app.handle(Command::Action(Action::CopySignals));
    app.handle(Command::Undo);
    assert_eq!(app.panels.waves(panel).unwrap().nav.clocks(), &before);
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 1);

    app.handle(Command::Action(Action::PasteSignals));
    assert_eq!(app.panels.waves(panel).unwrap().nav.clocks(), &after);
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 3);
    app.handle(Command::Undo);
    assert_eq!(app.panels.waves(panel).unwrap().nav.clocks(), &before);
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 1);
    app.handle(Command::Redo);
    assert_eq!(app.panels.waves(panel).unwrap().nav.clocks(), &after);
    assert_eq!(app.panels.waves(panel).unwrap().items().len(), 3);
}

#[test]
fn a_clock_generator_adds_as_a_ruler_or_as_a_waveform() {
    let (mut app, session, panel) = waves();
    let theme = Theme::one_dark();
    let h = session.hierarchy();
    let edges = match h.find_generator(&["top", "bus_clk"]) {
        Lookup::Found(id) => id,
        other => panic!("{other:?}"),
    };
    let member = Member::Generator(edges);
    assert_eq!(
        app.member_clock(a(member)),
        Some(a("top.bus_clk".to_owned()))
    );
    assert_eq!(
        app.member_clock(a(Member::Var(0))),
        None,
        "a variable declares no clock"
    );
    app.handle(Command::AddClockRulers(a_all(vec![member, Member::Var(0)])));
    app.handle(Command::AddClockRulers(a_all(vec![member])));
    frame(&mut app, panel, &theme);
    let w = app.panels.waves(panel).unwrap();
    assert_eq!(
        w.nav.clocks().rulers.as_deref(),
        Some(&[a("top.bus_clk".to_owned())][..])
    );
    assert_eq!(w.last_layout().rulers.height(), 16.0 * theme.zoom);
    assert_eq!(w.items().len(), 1, "a ruler adds no row");
    app.handle(Command::AddToWaves(a_all(vec![member])));
    let w = app.panels.waves(panel).unwrap();
    assert!(matches!(&w.items()[1].row, WaveRow::Clock(c) if c.key.item == "top.bus_clk"));
}

#[test]
fn a_ruler_context_menu_hides_it() {
    use volna_core::wave::model::{MenuAction, WaveMenuKind};
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.core_clk".into(),
    ))));
    app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(
        "top.bus_clk".into()
    ))));
    frame(&mut app, panel, &theme);
    let layout = app.panels.waves(panel).unwrap().last_layout().clone();
    let at = point(
        layout.waves.left() + 40.0,
        layout.rulers.top() + 1.5 * 16.0 * theme.zoom,
    );
    let right = PointerEvent::Down {
        position: at,
        button: MouseButton::Right,
        modifiers: Modifiers::default(),
    };
    app.handle(Command::Pointer(panel, right));
    let menu = app.panels.waves(panel).unwrap().menu.clone().unwrap();
    assert_eq!((menu.kind, menu.row), (WaveMenuKind::Ruler, 1));
    let hide = MenuAction::HideRuler(a("top.bus_clk".into()));
    assert!(
        menu.items()
            .any(|i| i.label == "Hide Ruler" && i.action == hide)
    );
    app.handle(Command::MenuSelect(panel, hide));
    frame(&mut app, panel, &theme);
    let w = app.panels.waves(panel).unwrap();
    assert_eq!(
        w.nav.clocks().rulers.as_deref(),
        Some(&[a("top.core_clk".to_owned())][..])
    );
    assert_eq!(w.last_layout().rulers.height(), 16.0 * theme.zoom);
    assert!(w.menu.is_none());
}

fn ruler_grid_item(
    app: &mut App,
    panel: PanelId,
    theme: &Theme,
    ruler: usize,
) -> volna_core::wave::model::MenuItem {
    frame(app, panel, theme);
    let layout = app.panels.waves(panel).unwrap().last_layout();
    let at = point(
        layout.waves.left() + 40.0,
        layout.rulers.top() + (ruler as f32 + 0.5) * 16.0 * theme.zoom,
    );
    app.handle(Command::Pointer(
        panel,
        PointerEvent::Down {
            position: at,
            button: MouseButton::Right,
            modifiers: Modifiers::default(),
        },
    ));
    app.panels
        .waves(panel)
        .unwrap()
        .menu
        .as_ref()
        .unwrap()
        .items()
        .find(|item| item.label == "Use as grid")
        .unwrap()
        .clone()
}

fn grid_lines(app: &mut App, panel: PanelId, theme: &Theme) -> Vec<f32> {
    use volna_core::scene::Prim;
    frame(app, panel, theme);
    let area = app.panels.waves(panel).unwrap().last_layout().waves;
    app.scene()
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Quad { rect, fill, .. }
                if rect.top() == area.top()
                    && rect.height() == area.height()
                    && rect.width() == 1.0
                    && (*fill == theme.wave_tick
                        || *fill == theme.wave_tick.with_alpha(theme.wave_tick.a * 0.5)) =>
            {
                Some(rect.left())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn ruler_grid_menu_switches_one_grid_and_restores_time_grid() {
    use volna_core::wave::model::MenuAction;
    for theme in [Theme::one_dark(), Theme::volna(false).zoomed(1.5)] {
        let (mut app, _, panel) = waves();
        for name in ["top.core_clk", "top.bus_clk"] {
            app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(name.into()))));
        }
        app.doc.shared.viewport.set(Viewport {
            start: 0.0,
            end: 10_000.0,
        });
        app.doc.shared.cursor = Some(4500);
        let time_grid = grid_lines(&mut app, panel, &theme);
        assert!(!time_grid.is_empty());
        let before = app.panels.waves(panel).unwrap().nav.spot(&app.doc);
        let selected = app
            .panels
            .waves(panel)
            .unwrap()
            .nav
            .clocks()
            .selected
            .clone();
        let bus = ruler_grid_item(&mut app, panel, &theme, 1);
        assert!(!bus.is_checked());
        app.handle(Command::MenuSelect(panel, bus.action));
        assert!(app.panels.waves(panel).unwrap().menu.is_none());
        let expected_bus: Vec<_> = [1000, 3000, 5000, 7000, 9000]
            .into_iter()
            .map(|time| waves_x(&app, panel, f64::from(time)).round())
            .collect();
        assert_eq!(grid_lines(&mut app, panel, &theme), expected_bus);
        assert_eq!(app.panels.waves(panel).unwrap().nav.spot(&app.doc), before);
        assert_eq!(
            app.panels.waves(panel).unwrap().nav.clocks().selected,
            selected
        );
        assert!(ruler_grid_item(&mut app, panel, &theme, 1).is_checked());

        let core = ruler_grid_item(&mut app, panel, &theme, 0);
        assert!(!core.is_checked());
        app.handle(Command::MenuSelect(panel, core.action));
        let expected_core: Vec<_> = core_edges()
            .into_iter()
            .take_while(|&t| t <= 10_000)
            .map(|time| waves_x(&app, panel, time as f64).round())
            .collect();
        assert_eq!(grid_lines(&mut app, panel, &theme), expected_core);
        assert!(!ruler_grid_item(&mut app, panel, &theme, 1).is_checked());
        let core = ruler_grid_item(&mut app, panel, &theme, 0);
        assert!(core.is_checked());
        app.handle(Command::MenuSelect(panel, core.action));
        assert_eq!(grid_lines(&mut app, panel, &theme), time_grid);
        app.handle(Command::Undo);
        assert_eq!(grid_lines(&mut app, panel, &theme), expected_core);
        app.handle(Command::Redo);
        assert_eq!(grid_lines(&mut app, panel, &theme), time_grid);

        let bus = ruler_grid_item(&mut app, panel, &theme, 1);
        app.handle(Command::MenuSelect(panel, bus.action));
        ruler_grid_item(&mut app, panel, &theme, 1);
        app.handle(Command::MenuSelect(
            panel,
            MenuAction::HideRuler(a("top.bus_clk".into())),
        ));
        assert_eq!(grid_lines(&mut app, panel, &theme), time_grid);
        app.handle(Command::Undo);
        assert_eq!(grid_lines(&mut app, panel, &theme), expected_bus);
        assert!(ruler_grid_item(&mut app, panel, &theme, 1).is_checked());
    }
}

#[test]
fn ruler_grid_choice_is_local_to_a_panel_and_survives_a_workspace() {
    use volna_core::panels::{Axis, PanelsCommand};
    let (mut app, session, panel) = waves();
    let theme = Theme::one_dark();
    for name in ["top.core_clk", "top.bus_clk"] {
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(name.into()))));
    }
    app.doc.shared.viewport.set(Viewport {
        start: 0.0,
        end: 10_000.0,
    });
    app.handle(Command::Panels(PanelsCommand::Split {
        panel,
        axis: Axis::Horizontal,
    }));
    let other = app.panels.focused_id();
    assert_ne!(other, panel);
    let other_grid = grid_lines(&mut app, other, &theme);
    let bus = ruler_grid_item(&mut app, panel, &theme, 1);
    app.handle(Command::MenuSelect(panel, bus.action));
    let chosen_grid = grid_lines(&mut app, panel, &theme);
    assert_eq!(grid_lines(&mut app, other, &theme), other_grid);
    assert!(!ruler_grid_item(&mut app, other, &theme, 1).is_checked());

    let saved = Workspace::capture(&app, volna_core::testing::paths("trace.vtr"), None).unwrap();
    let mut restored = App::new();
    restored.set_session(session);
    complete_pending(&mut restored);
    Workspace::parse(&saved.to_bytes().unwrap())
        .unwrap()
        .prepare(
            &restored,
            "file:///tmp/trace.vtr",
            "file:///tmp/trace.vtr.volna.json",
        )
        .unwrap()
        .commit(&mut restored)
        .unwrap();
    complete_pending(&mut restored);
    assert_eq!(grid_lines(&mut restored, panel, &theme), chosen_grid);
    assert!(ruler_grid_item(&mut restored, panel, &theme, 1).is_checked());
    assert_eq!(grid_lines(&mut restored, other, &theme), other_grid);
}

#[test]
fn spans_between_markers_count_cycles_and_zoom_on_a_double_click() {
    use volna_core::marker::{LaneHit, MarkerId};
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    for path in ["top.core_clk", "top.bus_clk"] {
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(path.into()))));
    }
    let edges = core_edges();
    for t in [edges[10], edges[50], edges[150]] {
        app.doc.shared.cursor = Some(t);
        app.handle(Command::Action(Action::AddOrRenameMarker));
    }
    let view = Viewport {
        start: edges[5] as f64,
        end: edges[60] as f64,
    };
    app.doc.shared.viewport.set(view);
    frame(&mut app, panel, &theme);
    let lane = app
        .panels
        .waves(panel)
        .unwrap()
        .last_layout()
        .marker_lane
        .clone();
    let firsts: Vec<usize> = lane.spans.iter().map(|s| s.first).collect();
    assert_eq!(
        firsts,
        [0, 1],
        "a span between the two, and one off the view"
    );
    assert!(lane.spans[1].x1 > lane.band.right());
    let span = &lane.spans[0];
    assert_eq!(
        span.labels[0], "13.36 ns · 40 core_clk · 6.7 bus_clk",
        "counted in each ruler clock: 0.37 and 0.05 into bus cycles 1 and 8"
    );
    let texts = |app: &mut App| -> Vec<String> {
        app.layout_panel(panel, BOUNDS, &theme, 1.0, &mut MonoMeasure)
            .unwrap();
        app.render_panel(panel, &theme, &mut MonoMeasure)
            .texts()
            .map(str::to_owned)
            .collect()
    };
    assert!(texts(&mut app).contains(&span.labels[0]));

    let (x0, x1) = lane.shown(span);
    let mid = point(
        f32::midpoint(x0, x1),
        lane.band.top() + lane.band.height() / 2.0,
    );
    assert_eq!(lane.hit(mid), Some(LaneHit::Span(0)));
    app.handle(Command::Pointer(
        panel,
        PointerEvent::Move { position: mid },
    ));
    app.tick(app.tooltip_deadline().expect("hover deadline"));
    let shown = texts(&mut app);
    for want in [
        "1 → 2 · double-click to zoom",
        "40 cycles",
        "1/Δt",
        "74.85 MHz",
    ] {
        assert!(shown.iter().any(|t| t == want), "{want} in {shown:?}");
    }

    click(&mut app, panel, mid);
    let cursor = app.doc.shared.cursor.unwrap();
    assert!(cursor > edges[10] && cursor < edges[50], "{cursor}");

    let undo = app.undo_label().map(str::to_owned);
    let id = |n| MarkerId::new(n).unwrap();
    app.handle(Command::ZoomToSpan(panel, id(1), id(2)));
    let v = app.doc.shared.viewport.target();
    let (a, b) = (edges[10] as f64, edges[50] as f64);
    assert!(v.start < a && v.end > b, "{v:?}");
    assert!((v.width() - (b - a) * 1.3).abs() < 1.0, "{v:?}");
    assert_eq!(app.undo_label().map(str::to_owned), undo);
}

#[test]
fn a_dragged_marker_snaps_to_the_selected_clock_and_copies_its_cycles() {
    let (mut app, _, panel) = waves();
    let theme = Theme::one_dark();
    for path in ["top.core_clk", "top.bus_clk"] {
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(path.into()))));
    }
    app.handle(Command::Clocks(ClockCommand::Select(a(
        "top.core_clk".into()
    ))));
    let edges = core_edges();
    app.doc.shared.viewport.set(Viewport {
        start: edges[5] as f64,
        end: edges[35] as f64,
    });
    app.doc.shared.cursor = Some(edges[10]);
    app.handle(Command::Action(Action::AddOrRenameMarker));
    frame(&mut app, panel, &theme);
    let chip = app
        .panels
        .waves(panel)
        .unwrap()
        .last_layout()
        .marker_lane
        .chips[0]
        .rect;
    let grab = point(chip.left() + 3.0, chip.top() + chip.height() / 2.0);
    let press = PointerEvent::Down {
        position: grab,
        button: MouseButton::Left,
        modifiers: Modifiers::default(),
    };
    app.handle(Command::Pointer(panel, press));
    let x = waves_x(&app, panel, edges[20] as f64) + (grab.x - chip.left()) + 2.0;
    app.handle(Command::Pointer(
        panel,
        PointerEvent::Move {
            position: point(x, grab.y),
        },
    ));
    app.handle(Command::Pointer(panel, PointerEvent::Up));
    assert_eq!(
        app.doc.markers()[0].time,
        edges[20],
        "snapped onto the edge"
    );
    assert_eq!(app.undo_label(), Some("Move marker 1"));

    frame(&mut app, panel, &theme);
    let chip = app
        .panels
        .waves(panel)
        .unwrap()
        .last_layout()
        .marker_lane
        .chips[0]
        .rect;
    let right = PointerEvent::Down {
        position: point(chip.left() + 3.0, chip.top() + 3.0),
        button: MouseButton::Right,
        modifiers: Modifiers::default(),
    };
    app.handle(Command::Pointer(panel, right));
    let id = app.doc.markers()[0].id;
    app.take_events();
    app.handle(Command::MenuSelect(
        panel,
        volna_core::wave::model::MenuAction::Lane(volna_core::marker::LaneVerb::Copy(id)),
    ));
    let text = app
        .take_events()
        .into_iter()
        .find_map(|e| match e {
            volna_core::Event::CopyText(text) => Some(text),
            _ => None,
        })
        .expect("copied");
    let trace = app.doc.name().unwrap();
    assert!(
        text.starts_with(&format!("{trace} marker 1 at "))
            && text.contains(" (core_clk 20, bus_clk "),
        "{text}"
    );
}

#[test]
fn the_navigator_counts_distances_in_the_selected_clock() {
    let (mut app, _, _) = waves();
    for path in ["top.core_clk", "top.bus_clk"] {
        app.handle(Command::Clocks(ClockCommand::ToggleRuler(a(path.into()))));
    }
    app.handle(Command::Clocks(ClockCommand::Select(a(
        "top.core_clk".into()
    ))));
    let edges = core_edges();
    for k in [10, 30] {
        app.doc.shared.cursor = Some(edges[k]);
        app.handle(Command::Action(Action::AddOrRenameMarker));
    }
    app.doc.shared.cursor = Some(edges[10]);
    app.handle(Command::Action(Action::SetReference));
    let rows = app.navigator_rows("");
    let far = rows[1].from_reference.as_deref().unwrap();
    assert!(far.ends_with(" · 20 core_clk"), "{far}");
    assert!(!far.contains("bus_clk"), "only the selected clock: {far}");
    assert!(
        rows[0]
            .from_reference
            .as_deref()
            .unwrap()
            .ends_with(" · 0 core_clk")
    );
}

#[test]
fn sub_pixel_bursts_of_a_gated_clock_draw_a_band() {
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut w = vtr::Writer::create(file.path()).unwrap();
    let top = w
        .scope_with(
            vtr::SourceOptions::new("top", None),
            vtr::ScopeType::Module,
            "top",
        )
        .unwrap();
    let clock = w.clock(vtr::SourceOptions::new("gclk", Some(top))).unwrap();
    for k in 0..2000u64 {
        w.clock_run(clock, k * 1000, 10).unwrap();
        w.clock_stop(clock, k * 1000 + 25).unwrap();
    }
    w.advance_time(2_000_000).unwrap();
    w.close().unwrap();
    let session = OpenSpec::Path(file.path().into()).open().unwrap();
    let h = session.hierarchy();
    let generator = match h.find_generator(&["top", "gclk"]) {
        Lookup::Found(id) => id,
        other => panic!("{other:?}"),
    };
    let mut app = App::new();
    app.set_session(session.clone());
    complete_pending(&mut app);
    app.handle(Command::AddToWaves(a_all(vec![Member::Generator(
        generator,
    )])));
    complete_pending(&mut app);
    let panel = app.panels.focused_id();
    let theme = Theme::one_dark();
    frame(&mut app, panel, &theme);
    let w = app.panels.waves(panel).unwrap();
    assert!(matches!(&w.items()[0].row, WaveRow::Clock(_)));
    let layout = w.last_layout();
    let (y, height) = layout.entry_span(0).unwrap();
    let row = Rect::from_xywh(layout.waves.left(), y, layout.waves.width(), height);
    let shade = theme.wave_signal.with_alpha(0.16);
    let band: f32 = app
        .scene()
        .quads()
        .filter(|(rect, fill)| *fill == shade && row.contains(rect.origin))
        .map(|(rect, _)| rect.width())
        .sum();
    assert!(
        band > layout.waves.width() * 0.9,
        "the bursts shade the row: {band} of {} px",
        layout.waves.width()
    );
}

#[test]
fn signal_ruler_key_survives_trace_regeneration_with_new_signal_ids() {
    let mut saved_key = None;
    for regenerated in [false, true] {
        let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
        let mut writer = vtr::Writer::create(file.path()).unwrap();
        let top = writer
            .scope_with(
                vtr::SourceOptions::new("top", None),
                vtr::ScopeType::Module,
                "",
            )
            .unwrap();
        let mut bit = |name| {
            writer
                .signal(
                    vtr::SourceOptions::new(name, Some(top)),
                    vtr::SignalKind::Bits {
                        width: 1,
                        states: 2,
                    },
                    vtr::VarType::Wire,
                    vtr::Direction::Implicit,
                )
                .unwrap()
        };
        if regenerated {
            bit("extra");
        }
        let clock = bit("clk");
        writer
            .set_default_signal_clock(top, clock, vtr::ClockEdge::Posedge)
            .unwrap();
        writer.emit_u64(clock, 0).unwrap();
        writer.advance_time(3).unwrap();
        writer.emit_u64(clock, 1).unwrap();
        writer.close().unwrap();
        let mut app = App::new();
        app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
        complete_pending(&mut app);
        let key = saved_key.get_or_insert_with(|| app.doc.clocks.iter().next().unwrap().key());
        let timeline = app
            .doc
            .clocks
            .find(key)
            .expect("saved ruler")
            .timeline()
            .unwrap();
        assert_eq!(timeline.edges_in((0, 3)).collect::<Vec<_>>(), [3]);
    }
}
