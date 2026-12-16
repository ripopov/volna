use serde_json::{Value, json};
use std::sync::Arc;
use volna_core::panels::{PanelId, PanelsCommand};
use volna_core::testing::ProceduralTrace;
use volna_core::testing::a_all;
use volna_core::trace::{TraceId, Traced};
use volna_core::workspace::{MAX_BYTES, Workspace, resolve_trace};
use volna_core::{Action, App, Command, LoadRequest, LoadResult};

const TRACE: &str = "vscode-remote://ssh-remote+board/home/user/trace.vtr";
const LOCATION: &str = "vscode-remote://ssh-remote+board/home/user/trace.vtr.volna.json";
fn app() -> App {
    let mut app = App::new();
    app.set_session(Arc::new(ProceduralTrace::new(100)));
    app.handle(Command::AddVars(a_all(vec![0, 1, 2])));
    app
}
fn open(app: &mut App) {
    let spec = volna_trace::session::OpenSpec::Bytes {
        name: "trace.vtr".into(),
        bytes: Vec::new(),
    };
    app.open_resource(spec, TRACE.into());
    volna_core::testing::complete_open(app, ProceduralTrace::session(100));
}
fn capture(app: &App) -> Workspace {
    Workspace::capture(app, volna_core::testing::paths("trace.vtr"), None).unwrap()
}
fn value(app: &App) -> Value {
    serde_json::to_value(capture(app)).unwrap()
}
fn prepare(value: &Value, app: &App) -> anyhow::Result<volna_core::workspace::RestorePlan> {
    Workspace::parse(&serde_json::to_vec(value)?).and_then(|ws| ws.prepare(app, TRACE, LOCATION))
}

#[test]
fn complete_round_trip_preserves_layout_rows_links_chrome_and_exact_times() {
    let mut app = app();
    app.handle(Command::Action(Action::SplitRight));
    app.handle(Command::Action(Action::ToggleCursorLink));
    app.handle(Command::Action(Action::ToggleViewportLink));
    let w = app.panels.focused_waves_mut().unwrap();
    w.nav.local_cursor = Some((1 << 54) + 19);
    w.nav
        .local_viewport
        .set(volna_core::wave::viewport::Viewport {
            start: -13.5,
            end: 420.25,
        });
    w.scroll_y = 2.5;
    w.scope.resize(235.0);
    app.doc.shared.cursor = Some(u64::MAX - 1);
    let id = app.doc.add_marker(u64::MAX - 2).unwrap();
    app.doc.rename_marker(id, "interrupt");
    app.handle(Command::SetFilter("clock".into()));
    app.handle(Command::Panels(PanelsCommand::Rename(
        app.panels.focused_id(),
        Some("decode".into()),
    )));
    let before = value(&app);
    let plan = prepare(&before, &app).unwrap();
    assert!(plan.report().notices.is_empty());
    plan.commit(&mut app).unwrap();
    assert_eq!(value(&app), before);
    assert_eq!(app.doc.shared.cursor, Some(u64::MAX - 1));
    assert_eq!(
        app.doc
            .add_marker(10)
            .map(volna_core::marker::MarkerId::get),
        Some(2)
    );
    assert_eq!(
        app.doc
            .markers()
            .iter()
            .map(|m| m.id.get())
            .collect::<Vec<_>>(),
        [2, 1]
    );
}

#[test]
fn missing_rows_scopes_and_unknown_translators_survive_without_guessing() {
    let mut app = app();
    let mut saved = value(&app);
    saved["panels"][0]["rows"][0]["signal"] = json!(["missing.scope", "escaped.signal"]);
    saved["panels"][0]["rows"][0]["nth"] = json!(3);
    saved["panels"][0]["rows"][0]["format"] = json!("future-format");
    saved["panels"][0]["rows"][1]["format"] = json!("future-bus");
    saved["sidebar"]["selected_scope"] = json!(["A", ["missing.scope"]]);
    saved["sidebar"]["expanded"] = json!([["A", ["missing.scope"]]]);
    let plan = prepare(&saved, &app).unwrap();
    assert_eq!(plan.report().notices.len(), 5);
    plan.commit(&mut app).unwrap();
    let row = app.panels.focused_waves().unwrap().signal(0).unwrap();
    assert!(row.source.signal().is_none());
    assert!(row.history.is_none());
    assert_eq!(value(&app), saved);
    app.handle(Command::Action(Action::SelectAll));
    app.handle(Command::Action(Action::CycleFormat));
    assert_ne!(value(&app)["panels"][0]["rows"][1]["format"], "future-bus");
}

#[test]
fn unknown_panel_payload_is_preserved_verbatim_including_large_integers() {
    let mut app = app();
    let mut saved = capture(&app);
    let raw = r#"{ "id": 999, "kind": "pipeline", "version": 47, "title": "future", "ticks":18446744073709551614, "payload" : [1, {"foo": true}] }"#;
    saved.panels.push(serde_json::from_str(raw).unwrap());
    saved.layout = volna_core::panels::Layout::Tabs {
        tabs: vec![app.panels.focused_id(), PanelId(999)],
        active: PanelId(999),
    }
    .into();
    saved.focused = PanelId(999);
    let plan = saved.prepare(&app, TRACE, LOCATION).unwrap();
    assert_eq!(plan.report().notices.len(), 1);
    plan.commit(&mut app).unwrap();
    assert_eq!(capture(&app).panels[1].get(), raw);
    app.handle(Command::Action(Action::NewPanel));
    assert_eq!(app.panels.focused_id(), PanelId(1000));
}

#[test]
fn invalid_restores_are_atomic_and_unlinked_null_cursor_is_required() {
    let mut app = app();
    let original = value(&app);
    let before = app.debug_state();
    let mut invalid = Vec::new();
    for (key, val) in [
        ("format", json!("other")),
        ("version", json!(1)),
        ("focused", json!(999)),
    ] {
        let mut v = original.clone();
        v[key] = val;
        invalid.push(v);
    }
    let mut v = original.clone();
    v["layout"]["center"]["tabs"] = json!([2, 2]);
    invalid.push(v);
    let mut v = original.clone();
    v["shared"]["viewport"]["end"] = json!(-100);
    invalid.push(v);
    let mut v = original.clone();
    v["panels"][0]["selected"] = json!([999]);
    invalid.push(v);
    let mut v = original.clone();
    v["panels"][0]["link"]["cursor"] = json!(false);
    invalid.push(v.clone());
    v["panels"][0]["cursor"] = Value::Null;
    prepare(&v, &app).unwrap().commit(&mut app).unwrap();
    assert_eq!(value(&app), v);
    prepare(&original, &app).unwrap().commit(&mut app).unwrap();
    let mut v = original.clone();
    v["shared"]["markers"] = json!([{"id":1,"time":1,"label":null},{"id":1,"time":2,"label":null}]);
    invalid.push(v);
    let mut v = original.clone();
    v["shared"]["markers"] = json!([{"id":0,"time":1,"label":null}]);
    invalid.push(v);
    let mut v = original.clone();
    v["traces"][0]["path"] = json!("different.vtr");
    invalid.push(v);
    for v in invalid {
        assert!(prepare(&v, &app).is_err(), "accepted {v}");
        assert_eq!(app.debug_state(), before);
        assert_eq!(value(&app), original);
    }
}

#[test]
fn stale_plan_cannot_replace_a_new_trace_and_timescale_mismatch_only_warns() {
    let mut app = app();
    let mut v = value(&app);
    v["traces"][0]["timescale"] = json!(-3);
    let plan = prepare(&v, &app).unwrap();
    assert_eq!(plan.report().notices.len(), 1);
    app.set_session(Arc::new(ProceduralTrace::new(20)));
    let before = app.debug_state();
    assert!(plan.commit(&mut app).is_err());
    assert_eq!(app.debug_state(), before);
}

#[test]
fn parser_rejects_truncation_oversized_files_and_excessive_nesting() {
    let bytes = capture(&app()).to_bytes().unwrap();
    for len in 0..bytes.len() {
        assert!(Workspace::parse(&bytes[..len]).is_err());
    }
    assert!(Workspace::parse(&vec![b' '; MAX_BYTES + 1]).is_err());
    let mut v = value(&app());
    for _ in 0..150 {
        v["layout"]["center"] =
            json!({"split":"horizontal","sizes":[1.0],"children":[v["layout"]["center"].take()]});
    }
    assert!(Workspace::parse(&serde_json::to_vec(&v).unwrap()).is_err());
}

#[test]
fn uri_resolution_preserves_scheme_authority_and_escaped_paths() {
    assert_eq!(resolve_trace("trace.vtr", LOCATION).unwrap(), TRACE);
    assert_eq!(
        resolve_trace("../other%20dir/a.vtr", LOCATION).unwrap(),
        "vscode-remote://ssh-remote+board/home/other%20dir/a.vtr"
    );
    assert_eq!(resolve_trace(TRACE, "storage:opaque").unwrap(), TRACE);
    assert!(resolve_trace("trace.vtr", "storage:opaque").is_err());
}

use volna_core::Instant;
use volna_core::workspace::persistence::{
    self, Candidate, Content, IDLE, Persistence, SaveTicket, Scheduler, Target,
};
fn file(uri: &str) -> Target {
    Target::File { uri: uri.into() }
}
fn scheduler() -> Scheduler {
    let mut s = Scheduler::default();
    s.policy = Persistence::Auto;
    s.begin(Some(file(LOCATION)), None).unwrap();
    s
}

#[test]
fn idle_scheduler_serializes_writes_and_only_acknowledges_the_exact_ticket() {
    let now = Instant::now();
    let mut s = scheduler();
    s.changed(now);
    assert!(s.next(now + IDLE / 2, false, false).is_none());
    assert!(s.next(now + IDLE, true, false).is_none());
    let first = s.next(now + IDLE * 2, false, false).unwrap();
    s.changed(now + IDLE * 2);
    assert!(s.next(now + IDLE * 4, false, true).is_none());
    let mut stale = first.clone();
    stale.epoch -= 1;
    assert!(!s.acknowledge(&stale, None, now));
    stale = first.clone();
    stale.target = file("file:///elsewhere.json");
    assert!(!s.acknowledge(&stale, None, now));
    assert!(s.acknowledge(&first, None, now));
    assert!(s.dirty());
    let latest = s.next(now + IDLE * 4, false, false).unwrap();
    assert!(!s.acknowledge(&first, None, now));
    assert!(s.acknowledge(&latest, None, now));
    assert!(!s.dirty());
    s.begin(Some(file(LOCATION)), None).unwrap();
    assert!(!s.acknowledge(&latest, None, now));
}

// Loading and explicitly overwriting a preset must leave subsequent autosaves beside the trace.
#[test]
fn opening_and_saving_a_named_workspace_keep_the_autosave_destination() {
    let mut app = persistent_app();
    let now = Instant::now();
    let source = file("vscode-remote://ssh-remote+board/home/user/presets/demo.volna.example.json");
    let mut preset = capture(&app);
    preset.traces[0].path = TRACE.into();
    preset.sidebar.filter = "from preset".into();
    app.open_workspace(source.clone(), &preset.to_bytes().unwrap())
        .unwrap();
    assert_eq!(app.variables.filter, "from preset");
    app.tick(now + IDLE * 2);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "from preset"
    );
    app.workspace_saved(ticket, None, now + IDLE * 2);

    app.handle_at(
        Command::SetFilter("explicit snapshot".into()),
        now + IDLE * 2,
    );
    app.save_workspace(Some(source.clone()));
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, source);
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "explicit snapshot"
    );
    app.workspace_saved(ticket, None, now + IDLE * 2);
    app.tick(now + IDLE * 4);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "explicit snapshot"
    );
    app.workspace_saved(ticket, None, now + IDLE * 4);
    app.handle_at(
        Command::SetFilter("after explicit save".into()),
        now + IDLE * 4,
    );
    app.tick(now + IDLE * 6);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "after explicit save"
    );
}

// A read-only trace keeps saving to its fallback after loading and explicitly saving a preset.
#[test]
fn preset_loads_and_named_copies_preserve_fallback_storage_and_its_base() {
    for target in [
        Target::Storage {
            key: "trace-workspace".into(),
        },
        Target::FallbackFile {
            uri: "file:///tmp/volna-fallback.volna.json".into(),
        },
    ] {
        let mut app = App::new();
        app.configure_persistence(Persistence::Auto);
        open(&mut app);
        let bytes = capture(&app).to_bytes().unwrap();
        let base = persistence::hash(&bytes);
        app.restore_candidates(
            TRACE,
            Candidate {
                target: file(LOCATION),
                content: Content::Bytes(bytes),
                writable: false,
            },
            Candidate {
                target: target.clone(),
                content: Content::Missing,
                writable: true,
            },
        );
        let mut preset = capture(&app);
        preset.sidebar.filter = "preset in fallback".into();
        let source = file(&resolve_trace("demo.volna.example.json", LOCATION).unwrap());
        app.open_workspace(source.clone(), &preset.to_bytes().unwrap())
            .unwrap();
        let now = Instant::now();
        app.tick(now + IDLE * 2);
        let (ticket, bytes) = emitted_save(&mut app);
        assert_eq!(ticket.target, target);
        let saved = Workspace::parse(&bytes).unwrap();
        assert_eq!(saved.supersedes, Some(base.clone()));
        assert_eq!(saved.sidebar.filter, "preset in fallback");
        app.workspace_saved(ticket, None, now + IDLE * 2);
        app.save_workspace(Some(source.clone()));
        let (ticket, bytes) = emitted_save(&mut app);
        assert_eq!(ticket.target, source);
        assert_eq!(Workspace::parse(&bytes).unwrap().supersedes, None);
        app.workspace_saved(ticket, None, now + IDLE * 2);
        app.handle_at(Command::SetFilter("later edit".into()), now + IDLE * 2);
        app.tick(now + IDLE * 4);
        let (ticket, bytes) = emitted_save(&mut app);
        assert_eq!(ticket.target, target);
        let saved = Workspace::parse(&bytes).unwrap();
        assert_eq!(saved.supersedes, Some(base));
        assert_eq!(saved.sidebar.filter, "later edit");
    }
}

// A named save queued behind an autosave must finish before another workspace replaces the visible view.
#[test]
fn a_pending_named_copy_saves_the_current_view_before_loading_a_preset() {
    let mut app = persistent_app();
    let now = Instant::now();
    let mut preset = capture(&app);
    preset.sidebar.filter = "loaded preset".into();
    app.handle(Command::SetFilter("first edit".into()));
    app.save_workspace(None);
    let (first, _) = emitted_save(&mut app);
    app.handle(Command::SetFilter("named snapshot".into()));
    let destination = file(&resolve_trace("copy.volna.json", LOCATION).unwrap());
    app.save_workspace(Some(destination.clone()));
    let source = file(&resolve_trace("demo.volna.example.json", LOCATION).unwrap());
    app.open_workspace(source.clone(), &preset.to_bytes().unwrap())
        .unwrap();
    app.workspace_saved(first, None, now);
    let mut copied = None;
    for _ in 0..6 {
        let writes = app
            .take_events()
            .into_iter()
            .filter_map(|event| match event {
                volna_core::Event::PersistWorkspace { ticket, bytes } => Some((ticket, bytes)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if writes.is_empty() {
            break;
        }
        for (ticket, bytes) in writes {
            assert_ne!(ticket.target, source);
            if ticket.target == destination {
                copied = Some(Workspace::parse(&bytes).unwrap().sidebar.filter);
            }
            app.workspace_saved(ticket, None, now);
        }
    }
    assert_eq!(copied.as_deref(), Some("named snapshot"));
    assert_eq!(app.variables.filter, "loaded preset");
    app.tick(now + IDLE * 2);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "loaded preset"
    );
}

// A failed named save can be retried without consuming the pending personal autosave.
#[test]
fn retrying_a_failed_named_copy_does_not_redirect_or_acknowledge_autosave() {
    let mut app = persistent_app();
    let now = Instant::now();
    app.handle_at(Command::SetFilter("unsaved edit".into()), now);
    let destination = file(&resolve_trace("copy.volna.json", LOCATION).unwrap());
    app.save_workspace(Some(destination.clone()));
    let (ticket, _) = emitted_save(&mut app);
    app.workspace_saved(ticket, Some("permission denied".into()), now);
    app.save_workspace(Some(destination.clone()));
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, destination);
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "unsaved edit"
    );
    app.workspace_saved(ticket, None, now);
    app.tick(now + IDLE * 2);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "unsaved edit"
    );
}

#[test]
fn errors_retry_the_same_target_and_suspension_requires_explicit_save() {
    let now = Instant::now();
    let mut s = scheduler();
    s.changed(now);
    let first = s.next(now, false, true).unwrap();
    s.acknowledge(&first, Some("disk full".into()), now);
    assert!(s.dirty());
    assert_eq!(s.error(), Some("disk full"));
    assert!(s.next(now + IDLE / 2, false, false).is_none());
    let retry = s.next(now + IDLE, false, false).unwrap();
    assert_eq!(retry.target, first.target);
    s.acknowledge(&retry, None, now);
    s.suspend("newer workspace".into());
    s.changed(now);
    assert!(s.next(now + IDLE, false, true).is_none());
    s.save();
    let explicit = s.next(now, false, false).unwrap();
    s.acknowledge(&explicit, None, now);
    assert!(!s.suspended());
    assert!(!s.dirty());
    let mut disabled = Scheduler::default();
    disabled.changed(now);
    disabled.save_to(file(LOCATION));
    assert!(disabled.next(now, false, true).is_none());
}

#[test]
fn tickets_keep_64_bit_identity_outside_javascript_numbers() {
    let ticket = SaveTicket {
        target: file(LOCATION),
        epoch: u64::MAX - 2,
        revision: u64::MAX - 1,
    };
    let json = serde_json::to_value(&ticket).unwrap();
    assert_eq!(json["epoch"], "18446744073709551613");
    assert_eq!(json["revision"], "18446744073709551614");
    assert_eq!(serde_json::from_value::<SaveTicket>(json).unwrap(), ticket);
}

#[test]
fn fallback_base_survives_permission_changes_and_disappearance_of_the_sidecar() {
    let side_bytes = capture(&app()).to_bytes().unwrap();
    let base = persistence::hash(&side_bytes);
    let mut fallback = capture(&app());
    fallback.traces[0].path = TRACE.into();
    fallback.supersedes = Some(base.clone());
    let fallback = Candidate {
        target: Target::Storage { key: TRACE.into() },
        content: Content::Bytes(fallback.to_bytes().unwrap()),
        writable: true,
    };
    let mut side = Candidate {
        target: file(LOCATION),
        content: Content::Bytes(side_bytes),
        writable: false,
    };
    for writable in [false, true] {
        side.writable = writable;
        let chosen = persistence::select(side.clone(), fallback.clone(), false).unwrap();
        assert_eq!(chosen.target, fallback.target);
        assert_eq!(chosen.supersedes, Some(base.clone()));
    }
    side.content = Content::Missing;
    let chosen = persistence::select(side.clone(), fallback.clone(), false).unwrap();
    assert_eq!(chosen.target, fallback.target);
    assert_eq!(chosen.supersedes, Some(base));
    let mut changed = capture(&app());
    changed.sidebar.filter = "changed".into();
    side.content = Content::Bytes(changed.to_bytes().unwrap());
    let chosen = persistence::select(side.clone(), fallback.clone(), false).unwrap();
    assert_eq!(chosen.target, side.target);
    assert_eq!(chosen.notices.len(), 1);
    side.content = Content::Error("permission denied".into());
    assert!(persistence::select(side, fallback, false).is_err());
}

fn persistent_app() -> App {
    let mut app = App::new();
    app.configure_persistence(Persistence::Auto);
    open(&mut app);
    app.restore_candidates(
        TRACE,
        Candidate {
            target: file(LOCATION),
            content: Content::Missing,
            writable: true,
        },
        Candidate {
            target: Target::Storage { key: TRACE.into() },
            content: Content::Missing,
            writable: true,
        },
    );
    app.take_events();
    app
}
fn emitted_save(app: &mut App) -> (SaveTicket, Vec<u8>) {
    app.take_events()
        .into_iter()
        .find_map(|event| match event {
            volna_core::Event::PersistWorkspace { ticket, bytes } => Some((ticket, bytes)),
            _ => None,
        })
        .expect("workspace write")
}

#[test]
fn app_autosave_tracks_edits_but_not_hover_noops_or_animation_frames() {
    use volna_core::wave::model::PointerEvent;
    let mut app = persistent_app();
    let now = Instant::now();
    app.handle_at(Command::AddVars(a_all(vec![0, 1])), now);
    let revision = app.workspace.scheduler.revision();
    app.handle_at(Command::MenuDismiss(app.panels.focused_id()), now);
    app.handle_at(
        Command::Pointer(
            app.panels.focused_id(),
            PointerEvent::Move {
                position: volna_core::geometry::point(30.0, 100.0),
            },
        ),
        now,
    );
    app.handle_at(Command::SetFilter(String::new()), now);
    assert_eq!(app.workspace.scheduler.revision(), revision);
    app.handle_at(Command::Action(Action::ZoomIn), now);
    let revision = app.workspace.scheduler.revision();
    app.tick(now + IDLE / 10);
    assert_eq!(app.workspace.scheduler.revision(), revision);
    app.tick(now + IDLE * 2);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.revision, revision);
    Workspace::parse(&bytes).unwrap();
    app.workspace_saved(ticket, None, now + IDLE * 2);
    assert!(!app.workspace.scheduler.dirty());
}

#[test]
fn automatic_corruption_suspends_saves_but_explicit_failures_leave_policy_and_state_intact() {
    let mut app = App::new();
    app.configure_persistence(Persistence::Auto);
    open(&mut app);
    let mut future = value(&app);
    future["version"] = json!(99);
    app.restore_candidates(
        TRACE,
        Candidate {
            target: file(LOCATION),
            content: Content::Bytes(serde_json::to_vec(&future).unwrap()),
            writable: true,
        },
        Candidate {
            target: Target::Storage { key: TRACE.into() },
            content: Content::Missing,
            writable: true,
        },
    );
    assert!(app.workspace.scheduler.suspended());
    app.handle(Command::AddVars(a_all(vec![0])));
    app.tick(Instant::now() + IDLE * 2);
    assert!(
        !app.take_events()
            .iter()
            .any(|e| matches!(e, volna_core::Event::PersistWorkspace { .. }))
    );
    let before = app.debug_state();
    let target = app.workspace.scheduler.target().cloned();
    assert!(app.open_workspace(file(LOCATION), b"invalid").is_err());
    assert_eq!(app.debug_state(), before);
    assert_eq!(app.workspace.scheduler.target(), target.as_ref());
    app.save_workspace(None);
    let (ticket, _) = emitted_save(&mut app);
    app.workspace_saved(ticket, None, Instant::now());
    assert!(!app.workspace.scheduler.suspended());
}

#[test]
fn invalid_open_workspace_preserves_live_traces_views_and_save_destination() {
    let mut app = persistent_app();
    let b = TraceId::from_letter('B').unwrap();
    app.add_resource(
        volna_trace::session::OpenSpec::Bytes {
            name: "other.vtr".into(),
            bytes: Vec::new(),
        },
        resolve_trace("other.vtr", LOCATION).unwrap(),
    );
    volna_core::testing::complete_open(&mut app, ProceduralTrace::session(100));
    app.handle(Command::AddVars(vec![
        Traced::new(TraceId::A, 0),
        Traced::new(b, 1),
    ]));
    app.doc.shared.cursor = Some(23);
    app.doc.add_marker(17).unwrap();
    app.handle(Command::Action(Action::SplitRight));
    volna_core::testing::complete_open(&mut app, ProceduralTrace::session(100));

    app.save_workspace(None);
    let (ticket, _) = emitted_save(&mut app);
    app.workspace_saved(ticket, None, Instant::now());
    assert!(!app.workspace.scheduler.dirty());
    assert!(!app.workspace.scheduler.suspended());
    let before = value(&app);
    let traces = app.doc.traces().ids().collect::<Vec<_>>();
    assert_eq!(traces, [TraceId::A, b]);
    let undo = app.undo_label().map(str::to_owned);
    let redo = app.redo_label().map(str::to_owned);
    let revision = app.workspace.scheduler.revision();

    let mut invalid = capture(&app);
    invalid.traces.retain(|trace| trace.letter == TraceId::A);
    invalid.shared.viewport.end = invalid.shared.viewport.start - 1.0;
    let bytes = invalid.to_bytes().unwrap();
    Workspace::parse(&bytes).unwrap();
    let destination = file(&resolve_trace("invalid.volna.json", LOCATION).unwrap());
    let result = app.open_workspace(destination, &bytes);

    assert_eq!(
        app.doc.traces().ids().collect::<Vec<_>>(),
        traces,
        "rejecting a workspace must not remove an existing trace"
    );
    assert_eq!(value(&app), before);
    assert_eq!(app.undo_label(), undo.as_deref());
    assert_eq!(app.redo_label(), redo.as_deref());
    assert_eq!(app.workspace.scheduler.target(), Some(&file(LOCATION)));
    assert_eq!(app.workspace.scheduler.revision(), revision);
    assert!(!app.workspace.scheduler.dirty());
    assert!(!app.workspace.scheduler.suspended());
    assert!(result.is_err(), "the invalid viewport must be rejected");

    app.take_events();
    app.handle(Command::SetFilter("after rejected restore".into()));
    app.tick(Instant::now() + IDLE * 2);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(Workspace::parse(&bytes).unwrap().traces.len(), 2);
}

#[test]
fn invalid_open_workspace_cannot_flush_live_edits_or_queue_trace_opens() {
    let mut app = persistent_app();
    app.handle(Command::AddVars(a_all(vec![0])));
    volna_core::testing::complete_open(&mut app, ProceduralTrace::session(100));
    assert!(app.workspace.scheduler.dirty());
    let before = value(&app);
    let revision = app.workspace.scheduler.revision();
    let undo = app.undo_label().map(str::to_owned);
    let mut incoming = before.clone();
    let mut secondary = incoming["traces"][0].clone();
    secondary["letter"] = json!("B");
    secondary["path"] = json!("file:///other.vtr");
    incoming["traces"].as_array_mut().unwrap().push(secondary);
    let destination = file(&resolve_trace("invalid.volna.json", LOCATION).unwrap());
    app.take_events();

    for (path, invalid) in [
        ("/shared/viewport/end", json!(-1)),
        (
            "/shared/markers",
            json!([
                {"id": 1, "time": 1, "label": null},
                {"id": 1, "time": 2, "label": null}
            ]),
        ),
        ("/shared/reference", json!({"marker": 99})),
        ("/sidebar/width", json!(-1)),
        ("/panels/0/selected", json!([999])),
        ("/panels/0/columns/scope/expanded_width", json!(-1)),
        ("/panels/0/link/cursor", json!(false)),
        ("/layout/center/tabs", json!([999])),
        ("/focused", json!(999)),
        ("/traces/0/path", json!("different.vtr")),
        ("/traces/1/letter", json!("A")),
        ("/traces/1/time_range", json!([100, 0])),
    ] {
        let mut invalid_workspace = incoming.clone();
        *invalid_workspace.pointer_mut(path).unwrap() = invalid;
        let bytes = serde_json::to_vec(&invalid_workspace).unwrap();
        Workspace::parse(&bytes).unwrap();
        assert!(
            app.open_workspace(destination.clone(), &bytes).is_err(),
            "accepted invalid {path}"
        );
        assert_eq!(value(&app), before, "changed state for {path}");
        assert_eq!(app.undo_label(), undo.as_deref());
        assert_eq!(app.workspace.scheduler.target(), Some(&file(LOCATION)));
        assert_eq!(app.workspace.scheduler.revision(), revision);
        assert!(app.workspace.scheduler.dirty());
        assert!(!app.workspace.scheduler.suspended());
        assert!(app.workspace.scheduler.outstanding().is_none());
        assert!(app.take_requests().is_empty(), "queued a load for {path}");
        assert!(
            !app.take_events()
                .iter()
                .any(|event| matches!(event, volna_core::Event::PersistWorkspace { .. })),
            "flushed live edits for {path}"
        );
    }
}

fn assert_cancelled_workspace_trace_open_can_save(in_flight: bool) {
    let mut app = persistent_app();
    assert!(!app.workspace.scheduler.dirty());
    let b = TraceId::from_letter('B').unwrap();
    let mut saved = capture(&app);
    let mut secondary = saved.traces[0].clone();
    secondary.letter = b;
    let directory = tempfile::tempdir().unwrap();
    secondary.path = url::Url::from_file_path(directory.path().join("other.vtr"))
        .unwrap()
        .into();
    secondary.name = "other.vtr".into();
    saved.traces.push(secondary);
    saved.shared.cursor = Some(23);
    let source = file(&resolve_trace("cancelled.volna.json", LOCATION).unwrap());
    app.open_workspace(source, &saved.to_bytes().unwrap())
        .unwrap();
    assert!(app.doc.traces().get(b).is_some());
    assert!(app.doc.session(b).is_none());
    assert!(app.workspace.scheduler.outstanding().is_none());

    let dispatched = if in_flight {
        let mut requests = app.take_requests();
        assert_eq!(requests.len(), 1);
        let LoadRequest::Open {
            trace, generation, ..
        } = requests.pop().unwrap()
        else {
            panic!("expected a trace open request");
        };
        assert_eq!(trace, b);
        Some(LoadResult::Opened {
            trace,
            generation,
            result: Ok(ProceduralTrace::session(100)),
        })
    } else {
        None
    };
    app.handle(Command::RemoveTrace(b));
    assert!(
        !app.take_requests()
            .iter()
            .any(|request| matches!(request, LoadRequest::Open { trace, .. } if *trace == b)),
        "cancellation must remove B's queued open"
    );
    if let Some(result) = dispatched {
        app.deliver(result);
    }
    assert_eq!(app.doc.traces().ids().collect::<Vec<_>>(), [TraceId::A]);

    app.take_events();
    app.save_workspace(None);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(app.workspace.scheduler.target(), Some(&file(LOCATION)));
    let restored = Workspace::parse(&bytes).unwrap();
    assert_eq!(restored.shared.cursor, Some(23), "the restore must finish");
    assert_eq!(restored.traces.len(), 1);
    assert_eq!(restored.traces[0].letter, TraceId::A);

    let now = Instant::now();
    app.workspace_saved(ticket, None, now);
    assert!(!app.workspace.scheduler.dirty());
    assert!(!app.workspace.scheduler.suspended());
    app.handle_at(Command::SetFilter("after cancelled open".into()), now);
    app.tick(now + IDLE * 2);
    let (ticket, bytes) = emitted_save(&mut app);
    assert_eq!(ticket.target, file(LOCATION));
    assert_eq!(
        Workspace::parse(&bytes).unwrap().sidebar.filter,
        "after cancelled open"
    );
}

#[test]
fn cancelling_a_queued_workspace_trace_open_finishes_restore_and_allows_saving() {
    assert_cancelled_workspace_trace_open_can_save(false);
}

#[test]
fn cancelling_an_in_flight_workspace_trace_open_ignores_late_completion_and_allows_saving() {
    assert_cancelled_workspace_trace_open_can_save(true);
}

#[test]
fn opening_closing_and_explicit_restore_wait_for_successful_flush() {
    let mut app = persistent_app();
    app.handle(Command::AddVars(a_all(vec![0, 1])));
    let saved = capture(&app).to_bytes().unwrap();
    app.handle(Command::Action(Action::SplitRight));
    app.open_workspace(file(LOCATION), &saved).unwrap();
    assert_eq!(app.panels.len(), 2);
    let (flush, _) = emitted_save(&mut app);
    app.workspace_saved(flush, Some("disk full".into()), Instant::now());
    assert_eq!(app.panels.len(), 2);
    app.open_workspace(file(LOCATION), &saved).unwrap();
    let (flush, _) = emitted_save(&mut app);
    app.workspace_saved(flush, None, Instant::now());
    assert_eq!(app.panels.len(), 1);
    app.handle(Command::Action(Action::SplitRight));
    app.close_trace();
    assert!(app.doc.is_loaded());
    let (flush, _) = emitted_save(&mut app);
    app.workspace_saved(flush, None, Instant::now());
    assert!(!app.doc.is_loaded());
}

#[test]
fn opaque_panel_rename_preserves_unknown_members_and_large_numbers() {
    let mut app = app();
    let mut saved = capture(&app);
    saved.panels.push(serde_json::from_str(r#"{"id":90,"kind":"future","version":9,"title":null,"number":18446744073709551614,"uninterpreted":1e999}"#).unwrap());
    saved.layout = volna_core::panels::Layout::Tabs {
        tabs: vec![app.panels.focused_id(), PanelId(90)],
        active: PanelId(90),
    }
    .into();
    saved.focused = PanelId(90);
    saved
        .prepare(&app, TRACE, LOCATION)
        .unwrap()
        .commit(&mut app)
        .unwrap();
    app.handle(Command::Panels(PanelsCommand::Rename(
        PanelId(90),
        Some("renamed".into()),
    )));
    let captured = capture(&app);
    let raw = captured.panels[1].get();
    assert!(raw.contains("18446744073709551614"));
    assert!(raw.contains("1e999"));
    assert!(raw.contains("renamed"));
}

#[test]
fn a_lone_start_panel_round_trips_and_gives_way_to_a_saved_waveform_panel() {
    let mut app = App::new();
    app.set_session(Arc::new(ProceduralTrace::new(100)));
    assert!(app.panels.focused().kind.is_start());
    let before = value(&app);
    assert_eq!(before["panels"][0]["kind"], "start");
    let plan = prepare(&before, &app).unwrap();
    assert!(plan.report().notices.is_empty());
    plan.commit(&mut app).unwrap();
    assert!(app.panels.focused().kind.is_start());
    assert_eq!(value(&app), before);
    app.handle(Command::AddVars(a_all(vec![0])));
    let after = value(&app);
    assert_eq!(after["panels"].as_array().unwrap().len(), 1);
    assert_eq!(after["panels"][0]["kind"], "waves");
}

#[test]
fn links_on_an_unfocused_panel_are_persistent_edits() {
    let mut app = persistent_app();
    app.handle(Command::Action(Action::NewPanel));
    let first = app.panels.focused_id();
    app.handle(Command::Action(Action::SplitRight));
    let focused = app.panels.focused_id();
    let revision = app.workspace.scheduler.revision();
    app.handle(Command::Panels(PanelsCommand::ToggleLink {
        panel: first,
        dim: volna_core::wave::model::LinkDim::Viewport,
    }));
    assert_eq!(app.panels.focused_id(), focused);
    assert_eq!(app.workspace.scheduler.revision(), revision + 1);
    assert!(!app.panels.waves(first).unwrap().nav.link.viewport);
}

#[test]
fn stale_panel_input_cannot_target_reused_saved_ids_and_new_ids_keep_increasing() {
    let mut app = app();
    let saved = capture(&app).to_bytes().unwrap();
    let generation = app.doc.generation();
    app.handle(Command::Action(Action::NewPanel));
    let highest = app.panels.focused_id();
    Workspace::parse(&saved)
        .unwrap()
        .prepare(&app, TRACE, LOCATION)
        .unwrap()
        .commit(&mut app)
        .unwrap();
    let before = value(&app);
    assert!(!app.handle_if_current(generation, Command::Action(Action::NewPanel)));
    assert_eq!(value(&app), before);
    assert!(app.handle_if_current(app.doc.generation(), Command::Action(Action::NewPanel)));
    assert!(app.panels.focused_id() > highest);
}

fn row_heights(app: &App) -> Vec<u8> {
    app.panels
        .focused_waves()
        .unwrap()
        .items()
        .iter()
        .map(|item| item.height().multiple())
        .collect()
}

#[test]
fn row_heights_round_trip_and_restore_tall_row_geometry() {
    use volna_core::Theme;
    use volna_core::geometry::Rect;
    let mut app = app();
    let theme = Theme::one_dark();
    let w = app.panels.focused_waves_mut().unwrap();
    w.selected = [1].into();
    w.anchor = Some(1);
    for _ in 0..5 {
        app.handle(Command::Action(Action::IncreaseRowHeight));
    }
    let w = app.panels.focused_waves_mut().unwrap();
    w.selected = [2].into();
    w.anchor = Some(2);
    for _ in 0..6 {
        app.handle(Command::Action(Action::IncreaseRowHeight));
    }
    assert_eq!(row_heights(&app), [1, 16, 32]);
    let saved = value(&app);
    let rows = &saved["panels"][0]["rows"];
    assert!(rows[0].get("height").is_none());
    assert_eq!(
        (&rows[1]["height"], &rows[2]["height"]),
        (&json!(16), &json!(32))
    );

    let mut restored = App::new();
    restored.set_session(Arc::new(ProceduralTrace::new(100)));
    prepare(&saved, &restored)
        .unwrap()
        .commit(&mut restored)
        .unwrap();
    assert_eq!(row_heights(&restored), [1, 16, 32]);
    assert_eq!(value(&restored), saved);
    let id = restored.panels.focused_id();
    restored.layout_panel(
        id,
        Rect::from_xywh(0.0, 0.0, 1200.0, 800.0),
        &theme,
        1.0,
        &mut volna_core::scene::MonoMeasure,
    );
    let layout = restored.panels.focused_waves().unwrap().last_layout();
    let top = layout.names.top();
    assert_eq!(
        (0..3)
            .map(|row| (layout.row_y(row) - top) / layout.row_h)
            .collect::<Vec<_>>(),
        [0.0, 1.0, 17.0]
    );
    assert_eq!(layout.row_height(1), 16.0 * layout.row_h);
    assert_eq!(layout.row_height(2), 32.0 * layout.row_h);
}

#[test]
fn unsupported_row_heights_reject_the_whole_restore() {
    let app = app();
    for height in [json!(0), json!(9), json!(33), json!("2"), json!(2.5)] {
        let mut saved = value(&app);
        saved["panels"][0]["rows"][0]["height"] = height.clone();
        assert!(prepare(&saved, &app).is_err(), "{height}");
    }
}

#[test]
fn row_height_changes_schedule_an_autosave() {
    use volna_core::wave::{RowHeight, model::MenuAction};
    let mut app = persistent_app();
    let now = Instant::now();
    app.handle_at(Command::AddVars(a_all(vec![0, 1])), now);
    app.handle(Command::Action(Action::SelectAll));
    for command in [
        Command::Action(Action::IncreaseRowHeight),
        Command::Action(Action::DecreaseRowHeight),
        Command::Action(Action::IncreaseRowHeight),
        Command::Action(Action::ResetRowHeight),
    ] {
        let revision = app.workspace.scheduler.revision();
        app.handle_at(command.clone(), now);
        assert!(app.workspace.scheduler.revision() > revision, "{command:?}");
    }
    let panel = app.panels.focused_id();
    app.handle_at(Command::OpenSignalMenu(panel), now);
    let revision = app.workspace.scheduler.revision();
    app.handle_at(
        Command::MenuSelect(panel, MenuAction::RowHeight(RowHeight::PRESETS[3])),
        now,
    );
    assert!(app.workspace.scheduler.revision() > revision);
    app.tick(now + IDLE * 2);
    let (_, bytes) = emitted_save(&mut app);
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["panels"][0]["rows"][1]["height"], json!(4));
}

fn restoring_app(policy: Persistence) -> App {
    let mut app = App::new();
    app.configure_persistence(policy);
    open(&mut app);
    app
}

#[test]
fn older_workspace_versions_are_discarded_and_overwritten() {
    let mut old = value(&app());
    old["version"] = json!(volna_core::workspace::VERSION - 1);
    let old = serde_json::to_vec(&old).unwrap();
    assert!(Workspace::is_outdated(&old));
    assert!(Workspace::parse(&old).is_err());
    let missing = || Candidate {
        target: Target::Storage { key: TRACE.into() },
        content: Content::Missing,
        writable: true,
    };
    for (policy, sidecar, fallback) in [
        (
            Persistence::Auto,
            Content::Bytes(old.clone()),
            Content::Missing,
        ),
        (
            Persistence::Auto,
            Content::Missing,
            Content::Bytes(old.clone()),
        ),
        (
            Persistence::Explicit(file(LOCATION)),
            Content::Bytes(old),
            Content::Missing,
        ),
    ] {
        let mut app = restoring_app(policy.clone());
        app.restore_candidates(
            TRACE,
            Candidate {
                target: file(LOCATION),
                content: sidecar,
                writable: true,
            },
            Candidate {
                content: fallback,
                ..missing()
            },
        );
        assert!(!app.workspace.scheduler.suspended(), "{policy:?}");
        assert!(
            app.workspace
                .notices
                .iter()
                .any(|n| n.contains("older Volna")),
            "{policy:?}: {:?}",
            app.workspace.notices
        );
        assert_eq!(app.workspace.scheduler.target(), Some(&file(LOCATION)));
        app.handle(Command::AddVars(a_all(vec![0])));
        app.tick(Instant::now() + IDLE * 2);
        let (ticket, bytes) = emitted_save(&mut app);
        assert_eq!(ticket.target, file(LOCATION));
        assert_eq!(
            Workspace::parse(&bytes).unwrap().version,
            volna_core::workspace::VERSION
        );
    }
    let mut newer = value(&app());
    newer["version"] = json!(volna_core::workspace::VERSION + 1);
    assert!(!Workspace::is_outdated(
        &serde_json::to_vec(&newer).unwrap()
    ));
    newer["version"] = json!(1);
    newer["format"] = json!("other");
    assert!(!Workspace::is_outdated(
        &serde_json::to_vec(&newer).unwrap()
    ));
}

#[test]
fn a_save_that_keeps_failing_the_same_way_notices_once() {
    let mut app = persistent_app();
    let now = Instant::now();
    app.handle_at(Command::AddVars(a_all(vec![0])), now);
    let mut t = now;
    for _ in 0..3 {
        t += IDLE * 2;
        app.tick(t);
        let (ticket, _) = emitted_save(&mut app);
        app.workspace_saved(ticket, Some("disk full".into()), t);
    }
    assert_eq!(app.workspace.notices, ["Workspace not saved: disk full"]);
}

#[test]
fn saves_refuse_excess_rows_without_acknowledging_or_overwriting_live_state() {
    let mut app = persistent_app();
    app.handle(Command::AddVars(a_all(vec![0])));
    while app.panels.focused_waves().unwrap().items().len() <= volna_core::workspace::MAX_ROWS {
        app.handle(Command::Action(volna_core::Action::SelectAll));
        app.handle(Command::Action(volna_core::Action::CopySignals));
        app.handle(Command::Action(volna_core::Action::PasteSignals));
    }
    let count = app.panels.focused_waves().unwrap().items().len();
    assert!(Workspace::capture(&app, volna_core::testing::paths("trace.vtr"), None).is_err());
    app.save_workspace(None);
    assert!(
        !app.take_events()
            .iter()
            .any(|e| matches!(e, volna_core::Event::PersistWorkspace { .. }))
    );
    assert!(app.workspace.scheduler.dirty());
    assert_eq!(app.panels.focused_waves().unwrap().items().len(), count);
    assert!(
        app.workspace
            .notices
            .iter()
            .any(|s| s.contains("too many workspace rows"))
    );
}

#[test]
fn serialization_refuses_bytes_above_the_reader_limit() {
    let mut saved = capture(&app());
    saved.sidebar.filter = "x".repeat(MAX_BYTES);
    assert!(saved.to_bytes().is_err());
}

#[test]
fn prepared_plans_reject_secondary_trace_set_changes_atomically() {
    for change in ["replace", "remove", "add"] {
        let mut app = app();
        let b = app.add_session(ProceduralTrace::session(100)).unwrap();
        app.handle(Command::AddVars(vec![Traced::new(b, 1)]));
        let plan = prepare(&value(&app), &app).unwrap();
        let generation = app.doc.generation();
        if change == "add" {
            app.add_session(ProceduralTrace::session(100)).unwrap();
        } else {
            app.handle(Command::RemoveTrace(b));
            if change == "replace" {
                assert_eq!(app.add_session(ProceduralTrace::session(100)).unwrap(), b);
            }
        }
        assert_eq!(app.doc.generation(), generation);
        let before = app.debug_state();
        let saved = value(&app);
        assert!(plan.commit(&mut app).is_err(), "accepted {change}");
        assert_eq!(app.debug_state(), before);
        assert_eq!(value(&app), saved);
    }
}

#[test]
fn prepared_plans_reject_a_trace_completing_after_resolution() {
    let mut app = app();
    app.handle(Command::AddTrace(volna_trace::session::OpenSpec::Bytes {
        name: "B.vtr".into(),
        bytes: vec![],
    }));
    let request = app
        .take_requests()
        .into_iter()
        .find(|r| matches!(r, LoadRequest::Open { .. }))
        .unwrap();
    let plan = prepare(&value(&app), &app).unwrap();
    let LoadRequest::Open {
        trace, generation, ..
    } = request
    else {
        unreachable!()
    };
    app.deliver(LoadResult::Opened {
        trace,
        generation,
        result: Ok(ProceduralTrace::session(100)),
    });
    let before = app.debug_state();
    assert!(plan.commit(&mut app).is_err());
    assert_eq!(app.debug_state(), before);
}

fn initial_opens() -> (App, Vec<(TraceId, u64)>) {
    let mut app = App::new();
    app.configure_persistence(Persistence::Auto);
    let spec = |name: &str| volna_trace::session::OpenSpec::Bytes {
        name: name.into(),
        bytes: vec![],
    };
    app.open_resource(spec("A.vtr"), TRACE.into());
    app.add_resource(spec("B.vtr"), "file:///B.vtr".into());
    let requests = app
        .take_requests()
        .into_iter()
        .filter_map(|r| match r {
            LoadRequest::Open {
                trace, generation, ..
            } => Some((trace, generation)),
            _ => None,
        })
        .collect();
    (app, requests)
}
fn finish_initial(app: &mut App, request: (TraceId, u64), success: bool) {
    app.deliver(LoadResult::Opened {
        trace: request.0,
        generation: request.1,
        result: if success {
            Ok(ProceduralTrace::session(100))
        } else {
            Err(anyhow::anyhow!("open failed"))
        },
    });
}
#[test]
fn secondary_completion_cannot_publish_primary_resource_events() {
    let (mut app, requests) = initial_opens();
    app.take_events();
    finish_initial(&mut app, requests[1], true);
    assert!(!app.take_events().iter().any(|e| matches!(
        e,
        volna_core::Event::TraceOpened { .. } | volna_core::Event::LoadWorkspace { .. }
    )));
    finish_initial(&mut app, requests[0], true);
    let events = app.take_events();
    assert_eq!(events.iter().filter(|e| matches!(e, volna_core::Event::LoadWorkspace { trace_uri } if trace_uri == TRACE)).count(), 1);
    assert_eq!(app.workspace.trace_uri.as_deref(), Some(TRACE));
}
#[test]
fn initial_completion_order_never_makes_primary_trace_undoable() {
    for order in [[0, 1], [1, 0]] {
        let (mut app, requests) = initial_opens();
        for i in order {
            finish_initial(&mut app, requests[i], true);
        }
        assert_eq!(app.undo_label(), Some("Add trace B"));
        app.handle(Command::Undo);
        assert!(app.doc.session(TraceId::A).is_some());
        assert!(app.doc.traces().get(requests[1].0).is_none());
    }
}
#[test]
fn failed_secondary_open_does_not_cancel_primary_workspace_loading() {
    let (mut app, requests) = initial_opens();
    finish_initial(&mut app, requests[1], false);
    finish_initial(&mut app, requests[0], true);
    app.restore_candidates(
        TRACE,
        Candidate {
            target: file(LOCATION),
            content: Content::Missing,
            writable: true,
        },
        Candidate {
            target: Target::Storage { key: TRACE.into() },
            content: Content::Missing,
            writable: true,
        },
    );
    assert_eq!(app.workspace.scheduler.target(), Some(&file(LOCATION)));
}

fn waiting_existing_secondary(
    in_flight: bool,
    same_uri: bool,
) -> (App, TraceId, Option<(TraceId, u64)>) {
    let mut source = app();
    let b = source.add_session(ProceduralTrace::session(100)).unwrap();
    source.handle(Command::AddVars(vec![Traced::new(b, 1)]));
    let mut saved = Workspace::capture(
        &source,
        |slot| {
            Ok(Some(if slot.id.is_a() {
                "trace.vtr".into()
            } else if same_uri {
                "file:///B.vtr".into()
            } else {
                "file:///saved-B.vtr".into()
            }))
        },
        None,
    )
    .unwrap();
    saved.shared.cursor = Some(23);
    let mut app = App::new();
    app.configure_persistence(Persistence::Auto);
    let spec = |name: &str| volna_trace::session::OpenSpec::Bytes {
        name: name.into(),
        bytes: vec![],
    };
    app.open_resource(spec("A.vtr"), TRACE.into());
    let a = app
        .take_requests()
        .into_iter()
        .find_map(|r| match r {
            LoadRequest::Open {
                trace, generation, ..
            } => Some((trace, generation)),
            _ => None,
        })
        .unwrap();
    app.add_resource(spec("B.vtr"), "file:///B.vtr".into());
    let dispatched = in_flight.then(|| {
        app.take_requests()
            .into_iter()
            .find_map(|r| match r {
                LoadRequest::Open {
                    trace, generation, ..
                } => Some((trace, generation)),
                _ => None,
            })
            .unwrap()
    });
    finish_initial(&mut app, a, true);
    app.restore_candidates(
        TRACE,
        Candidate {
            target: file(LOCATION),
            content: Content::Bytes(saved.to_bytes().unwrap()),
            writable: true,
        },
        Candidate {
            target: Target::Storage { key: TRACE.into() },
            content: Content::Missing,
            writable: true,
        },
    );
    (app, b, dispatched)
}
fn secondary_request(
    app: &mut App,
    b: TraceId,
    dispatched: Option<(TraceId, u64)>,
) -> (TraceId, u64) {
    dispatched.unwrap_or_else(|| {
        app.take_requests()
            .into_iter()
            .find_map(|r| match r {
                LoadRequest::Open {
                    trace, generation, ..
                } if trace == b => Some((trace, generation)),
                _ => None,
            })
            .unwrap()
    })
}
#[test]
fn automatic_restore_waits_for_existing_queued_and_in_flight_traces() {
    for in_flight in [false, true] {
        for same_uri in [false, true] {
            let (mut app, b, dispatched) = waiting_existing_secondary(in_flight, same_uri);
            assert_ne!(
                app.doc.shared.cursor,
                Some(23),
                "restore committed before B settled"
            );
            let request = secondary_request(&mut app, b, dispatched);
            finish_initial(&mut app, request, true);
            assert_eq!(app.doc.shared.cursor, Some(23));
            let row = app.panels.focused_waves().unwrap().signal(3).unwrap();
            assert!(row.source.signal().is_some());
            assert_eq!(row.source.var(), Some(Traced::new(b, 1)));
            assert_eq!(app.workspace.scheduler.target(), Some(&file(LOCATION)));
        }
    }
}
#[test]
fn automatic_restore_settles_existing_trace_failure() {
    let (mut app, b, dispatched) = waiting_existing_secondary(true, true);
    assert_ne!(app.doc.shared.cursor, Some(23));
    let request = secondary_request(&mut app, b, dispatched);
    finish_initial(&mut app, request, false);
    assert_eq!(app.doc.shared.cursor, Some(23));
    assert!(
        app.panels
            .focused_waves()
            .unwrap()
            .signal(3)
            .unwrap()
            .source
            .signal()
            .is_none()
    );
    app.take_events();
    app.save_workspace(None);
    emitted_save(&mut app);
}
#[test]
fn automatic_restore_settles_existing_trace_cancellation_and_ignores_late_results() {
    for in_flight in [false, true] {
        let (mut app, b, dispatched) = waiting_existing_secondary(in_flight, true);
        assert_ne!(app.doc.shared.cursor, Some(23));
        app.handle(Command::RemoveTrace(b));
        if let Some(request) = dispatched {
            finish_initial(&mut app, request, true);
        }
        assert!(app.doc.traces().get(b).is_none());
        assert_eq!(app.doc.shared.cursor, Some(23));
        app.take_events();
        app.save_workspace(None);
        emitted_save(&mut app);
    }
}

#[test]
fn cancelling_a_table_resize_after_a_save_persists_the_restored_width() {
    use volna_core::geometry::{Modifiers, MouseButton, Rect, point};
    use volna_core::table::TableCommand;
    use volna_core::wave::PointerEvent;
    use volna_trace::data::Member;

    let mut app = persistent_app();
    let now = Instant::now();
    app.handle_at(
        Command::OpenTable {
            selected: a_all(vec![Member::Var(0)]),
            clicked: None,
        },
        now,
    );
    let panel = app.panels.focused_id();
    app.handle_at(
        Command::Table(
            panel,
            TableCommand::ResizeColumn {
                source_index: 1,
                width: 300.0,
            },
        ),
        now,
    );
    app.layout_panel(
        panel,
        Rect::from_xywh(0.0, 0.0, 1200.0, 600.0),
        &volna_core::Theme::one_dark(),
        1.0,
        &mut volna_core::scene::MonoMeasure,
    )
    .unwrap();
    let edge = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .layout
        .columns[1]
        .resize;
    let position = point(edge.left() + edge.width() / 2.0, edge.top() + 10.0);
    app.handle_at(
        Command::Pointer(
            panel,
            PointerEvent::Down {
                position,
                button: MouseButton::Left,
                modifiers: Modifiers::default(),
            },
        ),
        now,
    );
    app.handle_at(
        Command::Pointer(
            panel,
            PointerEvent::Move {
                position: point(position.x + 100.0, position.y),
            },
        ),
        now,
    );
    app.save_workspace(None);
    let (ticket, bytes) = emitted_save(&mut app);
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    let table = saved["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == "table")
        .unwrap();
    assert_eq!(table["widths"][1], json!(400.0));
    app.workspace_saved(ticket, None, now);
    assert!(!app.workspace.scheduler.dirty());

    app.handle_at(Command::Action(Action::ClearSelection), now);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.widths[1], Some(300.0));
    assert!(!table.dragging());
    assert!(app.workspace.scheduler.dirty());
    app.tick(now + IDLE * 2);
    let (_, bytes) = emitted_save(&mut app);
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    let table = saved["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == "table")
        .unwrap();
    assert_eq!(table["widths"][1], json!(300.0));
}

#[test]
fn a_shared_timeline_divider_drag_schedules_an_autosave() {
    use volna_core::geometry::{Modifiers, MouseButton, Rect, point};
    use volna_core::wave::PointerEvent;
    for scope_column in [false, true] {
        let mut app = persistent_app();
        let now = Instant::now();
        app.handle_at(Command::AddVars(a_all(vec![0])), now);
        let first = app.panels.focused_id();
        app.handle_at(Command::Action(Action::SplitDown), now);
        let second = app.panels.focused_id();
        let theme = volna_core::Theme::one_dark();
        app.layout_panel(
            second,
            Rect::from_xywh(0.0, 0.0, 1200.0, 600.0),
            &theme,
            1.0,
            &mut volna_core::scene::MonoMeasure,
        )
        .unwrap();
        let layout = app.panels.waves(second).unwrap().last_layout();
        let split = if scope_column {
            layout.scopes_split
        } else {
            layout.values_split
        };
        let position = point(split.left() + split.width() / 2.0, split.top() + 100.0);
        app.handle_at(
            Command::Pointer(
                second,
                PointerEvent::Down {
                    position,
                    button: MouseButton::Left,
                    modifiers: Modifiers::default(),
                },
            ),
            now,
        );
        let revision = app.workspace.scheduler.revision();
        app.handle_at(
            Command::Pointer(
                second,
                PointerEvent::Move {
                    position: point(600.0, position.y),
                },
            ),
            now,
        );
        assert!(app.workspace.scheduler.revision() > revision);
        app.handle_at(Command::Pointer(second, PointerEvent::Up), now);
        app.tick(now + IDLE * 2);
        let (_, bytes) = emitted_save(&mut app);
        let saved = Workspace::parse(&bytes).unwrap();
        assert_eq!(saved.timeline_dividers[0].panels, vec![first, second]);
        assert_eq!(
            saved.timeline_dividers[0].width,
            if scope_column { 500.0 } else { 600.0 }
        );
        if scope_column {
            assert_eq!(app.panels.waves(second).unwrap().scope.width(), 208.0);
        }
    }
}

#[test]
fn auxiliary_window_trees_round_trip_without_copying_panel_models() {
    let mut app = app();
    app.handle(Command::Action(Action::SplitRight));
    let panel = app.panels.focused_id();
    app.handle(Command::Panels(PanelsCommand::MoveToNewWindow(panel)));
    app.handle(Command::Action(Action::SplitDown));
    let before = value(&app);
    assert_eq!(before["layout"]["windows"].as_object().unwrap().len(), 1);
    assert_eq!(before["panels"].as_array().unwrap().len(), 3);
    let plan = prepare(&before, &app).unwrap();
    plan.commit(&mut app).unwrap();
    assert_eq!(value(&app), before);
    app.panels.validate().unwrap();
}
