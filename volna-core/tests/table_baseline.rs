//! Headless vertical-slice checks for the reduced table panel.

use std::path::PathBuf;
use volna_core::testing::{a_all, complete_pending};
use volna_core::trace::TraceId;

use volna_core::app::{App, Command, PanelLayout};
use volna_core::geometry::Rect;
use volna_core::scene::MonoMeasure;
use volna_core::table::columns::TransactionColumn;
use volna_core::table::{RowIdentity, TableCommand, TableSource, TableState};
use volna_core::workspace::Workspace;
use volna_core::{Instant, Theme};
use volna_trace::data::Member;
use volna_trace::session::{OpenSpec, Session};

fn fixture() -> std::sync::Arc<dyn Session> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../volna/examples/pipeline_showcase.vtr");
    OpenSpec::Path(path).open().unwrap()
}

fn frame(app: &mut App, panel: volna_core::panels::PanelId) {
    let bounds = Rect::from_xywh(0.0, 0.0, 1000.0, 500.0);
    assert!(matches!(
        app.layout_panel(panel, bounds, &Theme::one_dark(), 1.0, &mut MonoMeasure),
        Some(PanelLayout::Table(_))
    ));
    app.render_panel(panel, &Theme::one_dark(), &mut MonoMeasure);
}

fn log_fixture() -> std::sync::Arc<dyn Session> {
    use vtr::Recorder;
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = vtr::Writer::create(file.path()).unwrap();
    let logger = writer
        .logger(vtr::SourceOptions::new("logs", None))
        .unwrap();
    for (time, severity, value) in [(10, 3, "zebra"), (20, 2, "alpha"), (30, 4, "omega")] {
        let callsite = vtr::logging::declare::<String>(
            &mut writer,
            vtr::logging::CallsiteOptions {
                severity,
                ..vtr::logging::CallsiteOptions::new("message: {}")
            },
        )
        .unwrap();
        writer.advance_time(time).unwrap();
        writer
            .log(logger, callsite, &value.to_owned(), None)
            .unwrap();
    }
    writer.close().unwrap();
    OpenSpec::Path(file.path().into()).open().unwrap()
}

fn finish_query(app: &mut App, panel: volna_core::panels::PanelId) {
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        app.tick(Instant::now());
        let table = app.panels.get(panel).unwrap().kind.table().unwrap();
        assert!(table.query_error.is_none(), "{:?}", table.query_error);
        if !table.querying() {
            break;
        }
        assert!(Instant::now() < deadline, "table query did not finish");
        std::thread::yield_now();
    }
    frame(app, panel);
}

#[test]
fn raw_duration_and_its_search_survive_workspace_restore() {
    use vtr::{Recorder, SourceOptions};
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = vtr::Writer::create(file.path()).unwrap();
    let clock = writer.clock(SourceOptions::new("clk", None)).unwrap();
    let g = writer
        .transactions::<()>(SourceOptions::new("work", None), "TX")
        .unwrap();
    writer.associate_clock(g, clock).unwrap();
    let tx = writer.begin_at(g, 0, &(), None).unwrap();
    writer.end_at(tx, 10, vtr::Status::Ok).unwrap();
    writer.clock_run(clock, 0, 2).unwrap();
    writer.advance_time(20).unwrap();
    writer.close().unwrap();
    let mut app = App::new();
    app.handle(Command::Open(OpenSpec::Path(file.path().into())));
    complete_pending(&mut app);
    let volna_trace::data::source::Lookup::Found(id) = app
        .doc
        .hierarchy(TraceId::A)
        .unwrap()
        .find_generator(&["work"])
    else {
        panic!()
    };
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(id)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let duration = |app: &App| {
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .cell_text(0, 2, 256)
            .unwrap()
    };
    assert_eq!(duration(&app), "5");
    app.handle(Command::Table(
        panel,
        TableCommand::ColumnFormat {
            source_index: 2,
            translator: Some("time".into()),
        },
    ));
    assert_eq!(duration(&app), "10");
    app.handle(Command::Table(panel, TableCommand::Search("10".into())));
    finish_query(&mut app, panel);
    let saved = Workspace::capture(
        &app,
        volna_core::testing::paths("file:///tmp/clock.vtr"),
        None,
    )
    .unwrap();
    Workspace::parse(&saved.to_bytes().unwrap())
        .unwrap()
        .prepare(
            &app,
            "file:///tmp/clock.vtr",
            "file:///tmp/clock.vtr.volna.json",
        )
        .unwrap()
        .commit(&mut app)
        .unwrap();
    complete_pending(&mut app);
    finish_query(&mut app, panel);
    assert_eq!(
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .search(),
        "10"
    );
    assert_eq!(duration(&app), "10");
}

#[test]
fn unlabeled_records_open_and_reset_to_identity_and_timing() {
    use vtr::{Recorder, SourceOptions, Status, Value, Writer};
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let generator = writer
        .transactions::<()>(SourceOptions::new("requests", None), "REQUEST")
        .unwrap();
    let key = writer.intern("channel").unwrap();
    for time in [1, 3] {
        let tx = writer.begin_at(generator, time, &(), None).unwrap();
        if time == 3 {
            writer
                .attribute(tx.owner(), key, Value::Text("east".into()))
                .unwrap();
        }
        writer.end_at(tx, time + 1, Status::Ok).unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    let headings = |app: &mut App| {
        frame(app, panel);
        let table = app.panels.get(panel).unwrap().kind.table().unwrap();
        table
            .layout
            .columns
            .iter()
            .map(|c| table.column_title(c.source_index).to_owned())
            .collect::<Vec<_>>()
    };
    let expected = ["ID", "Begin", "End", "Duration", "Status"];
    assert_eq!(headings(&mut app), expected);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    let channel = table
        .loaded_generator()
        .unwrap()
        .attribute_catalogue()
        .iter()
        .find(|a| a.key == "attributes.channel")
        .unwrap();
    assert_eq!(channel.rows, 1);
    app.handle(Command::Table(
        panel,
        TableCommand::ShowTransactionColumn(TransactionColumn::Attribute(channel.key.clone())),
    ));
    assert!(headings(&mut app).contains(&"attributes.channel".to_owned()));
    app.handle(Command::Table(panel, TableCommand::ResetColumns));
    assert_eq!(headings(&mut app), expected);
}

#[test]
fn logs_can_explicitly_open_a_table_with_formatted_filterable_sortable_columns() {
    let mut app = App::new();
    app.set_session(log_fixture());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.len(), 3);
    assert_eq!(
        table
            .layout
            .columns
            .iter()
            .map(|c| table.column_title(c.source_index))
            .collect::<Vec<_>>(),
        ["Time", "Severity", "Message"]
    );
    assert_eq!(
        table.window.rows[0]
            .cells
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        ["10", "warn (3)", "message: zebra"]
    );
    let message = table.layout.columns[2].source_index;
    let severity = table.layout.columns[1].source_index;
    assert!(table.layout.columns[2].rect.width() > table.layout.body.width() / 2.0);
    assert!((table.layout.content_width - table.layout.body.width()).abs() < 0.01);

    app.handle(Command::Table(panel, TableCommand::SortColumn(severity)));
    finish_query(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(
        (0..3).map(|row| table.row_time(row)).collect::<Vec<_>>(),
        [Some(20), Some(10), Some(30)]
    );
    app.handle(Command::Table(panel, TableCommand::SortColumn(message)));
    app.handle(Command::Table(
        panel,
        TableCommand::SetFilter {
            source_index: message,
            filter: Some(volna_core::table::filter::ColumnFilter {
                query: "message:".into(),
                ..Default::default()
            }),
        },
    ));
    finish_query(&mut app, panel);
    assert_eq!(
        app.panels.get(panel).unwrap().kind.table().unwrap().len(),
        3
    );
    app.handle(Command::Table(
        panel,
        TableCommand::SetFilter {
            source_index: severity,
            filter: Some(volna_core::table::filter::ColumnFilter {
                query: ">= 3".into(),
                mode: volna_core::table::filter::FilterMode::Expression,
                ..Default::default()
            }),
        },
    ));
    finish_query(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.len(), 2);
    assert_eq!(
        table
            .window
            .rows
            .iter()
            .map(|r| r.cells[2].text.as_str())
            .collect::<Vec<_>>(),
        ["message: omega", "message: zebra"]
    );
    app.handle(Command::Table(panel, TableCommand::ClearFilters));
    finish_query(&mut app, panel);
    assert_eq!(
        app.panels.get(panel).unwrap().kind.table().unwrap().len(),
        3
    );
}

#[test]
fn log_table_customization_survives_waveform_activation_restore_and_reset_undo() {
    let mut app = App::new();
    app.set_session(log_fixture());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let message = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .layout
        .columns[2]
        .source_index;
    for command in [
        TableCommand::ResizeColumn {
            source_index: message,
            width: 250.0,
        },
        TableCommand::MoveColumn {
            source_index: message,
            before: Some(1),
        },
        TableCommand::ToggleTransactionColumn(TransactionColumn::Id),
    ] {
        app.handle(Command::Table(panel, command));
    }
    let columns = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .columns
        .get()
        .clone();
    let count = app.panels.len();
    app.handle(Command::ActivateMembers(a_all(vec![
        Member::Generator(0),
        Member::Generator(0),
    ])));
    assert_eq!(app.panels.len(), count + 1);
    assert!(app.panels.focused().kind.waves().is_some());
    let saved = Workspace::capture(
        &app,
        volna_core::testing::paths("file:///tmp/logs.vtr"),
        None,
    )
    .unwrap();
    Workspace::parse(&saved.to_bytes().unwrap())
        .unwrap()
        .prepare(
            &app,
            "file:///tmp/logs.vtr",
            "file:///tmp/logs.vtr.volna.json",
        )
        .unwrap()
        .commit(&mut app)
        .unwrap();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.columns.get(), &columns);
    assert_eq!(table.column_title(message), "Message");
    assert_eq!(table.layout.columns[0].rect.width(), 250.0);
    app.handle(Command::Table(panel, TableCommand::ResetColumns));
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(
        table
            .layout
            .columns
            .iter()
            .map(|c| table.column_title(c.source_index))
            .collect::<Vec<_>>(),
        ["Time", "Severity", "Message"]
    );
    assert!(table.layout.columns[2].rect.width() > table.layout.body.width() / 2.0);
    app.handle(Command::Undo);
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.columns.get(), &columns);
    assert_eq!(table.widths[message], Some(250.0));
}

#[test]
fn copying_a_log_row_uses_the_displayed_columns_and_formatted_message() {
    let mut app = App::new();
    app.set_session(log_fixture());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    app.handle(Command::Table(panel, TableCommand::Select(0)));
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n10\twarn (3)\tmessage: zebra"
    );
}

#[test]
fn log_table_keeps_generic_attribute_sizing_when_message_is_hidden_or_resized() {
    for hide_message in [false, true] {
        let mut app = App::new();
        app.set_session(log_fixture());
        app.handle(Command::OpenTable {
            selected: a_all(vec![Member::Generator(0)]),
            clicked: None,
        });
        let panel = app.panels.focused_id();
        complete_pending(&mut app);
        frame(&mut app, panel);
        let message = app
            .panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .layout
            .columns[2]
            .source_index;
        let command = if hide_message {
            TableCommand::ToggleTransactionColumn(TransactionColumn::Attribute(
                "log.message".into(),
            ))
        } else {
            TableCommand::ResizeColumn {
                source_index: message,
                width: 200.0,
            }
        };
        app.handle(Command::Table(panel, command));
        app.handle(Command::Table(
            panel,
            TableCommand::ShowTransactionColumn(TransactionColumn::Attributes),
        ));
        frame(&mut app, panel);
        let table = app.panels.get(panel).unwrap().kind.table().unwrap();
        assert!((table.layout.content_width - table.layout.body.width()).abs() < 0.01);
        if !hide_message {
            assert_eq!(
                table
                    .layout
                    .columns
                    .iter()
                    .find(|c| c.source_index == message)
                    .unwrap()
                    .rect
                    .width(),
                200.0
            );
        }
        let attributes = table
            .layout
            .columns
            .iter()
            .find(|c| table.column_title(c.source_index) == "Attributes · preview")
            .unwrap()
            .source_index;
        app.handle(Command::Table(
            panel,
            TableCommand::ResizeColumn {
                source_index: attributes,
                width: 200.0,
            },
        ));
        frame(&mut app, panel);
        let table = app.panels.get(panel).unwrap().kind.table().unwrap();
        assert!(table.layout.content_width < table.layout.body.width());
    }
}

#[test]
fn generator_table_loads_selects_follows_copies_and_keeps_bounded_rows() {
    let session = fixture();
    let mut app = App::new();
    app.set_session(session.clone());
    complete_pending(&mut app);
    let budget = app
        .doc
        .session(TraceId::A)
        .unwrap()
        .memory_budget()
        .unwrap();
    let session_bytes = budget.used();
    assert!(session_bytes > 0, "the native VTR owner must be admitted");
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    let pending = app.take_requests();
    assert!(matches!(
        app.panels.get(panel).unwrap().kind.table().unwrap().state,
        TableState::Loading
    ));
    app.handle(Command::Table(panel, TableCommand::Cancel));
    app.handle(Command::Table(panel, TableCommand::Retry));
    complete_pending(&mut app);
    for request in pending {
        app.deliver(request.fail(anyhow::anyhow!("cancelled load")));
    }
    assert!(
        budget.used() > session_bytes + volna_core::table::model::PANEL_BYTES,
        "the native track and table must share the session ledger"
    );
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(matches!(table.state, TableState::Ready));
    assert!(table.len() > 20);
    assert!(table.window.rows.len() <= 256);
    assert!(matches!(table.source, TableSource::Generator(_)));

    let now = Instant::now();
    app.handle_at(Command::Table(panel, TableCommand::GoTo(10)), now);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(matches!(table.active, Some(RowIdentity::Transaction(_))));
    assert_eq!(app.doc.shared.cursor, table.row_time(10));
    assert!(
        table
            .copy_tsv()
            .unwrap()
            .starts_with("Label\tID\tBegin\tDuration\tStatus\n")
    );

    let selection = app.doc.selection().expect("the row is the selection");
    assert_eq!(selection.origin, panel);
    assert_eq!(
        Some(volna_core::table::RowIdentity::Transaction(selection.id)),
        app.panels.get(panel).unwrap().kind.table().unwrap().active
    );
    app.handle(Command::Table(
        panel,
        TableCommand::ShowTransactionColumn(TransactionColumn::Id),
    ));
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(
        table.accessible_rows().count() <= volna_core::table::layout::MAX_PREPARED_ROWS as usize
    );
    assert!(app.scene().texts().any(|text| text == "ID (hex)"));
}

#[test]
fn fixed_signal_set_builds_shared_change_axis_and_workspace_reopens_at_first_row() {
    let session = fixture();
    let mut app = App::new();
    app.set_session(session.clone());
    assert!(session.hierarchy().var_count() >= 2);
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Var(0), Member::Var(1)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(matches!(table.source, TableSource::Signals(_)));
    assert!(!table.is_empty());
    let time = table.row_time(0).unwrap();
    app.handle(Command::Table(panel, TableCommand::Select(0)));
    assert_eq!(app.doc.shared.cursor, Some(time));
    let tsv = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .copy_tsv()
        .unwrap();
    assert!(tsv.starts_with("Time\t"));
    app.handle(Command::Table(
        panel,
        TableCommand::NumberFormat("bin".into()),
    ));
    app.handle(Command::Table(
        panel,
        TableCommand::ColumnFormat {
            source_index: 1,
            translator: Some("udec".into()),
        },
    ));
    let formats = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .formats
        .get()
        .clone();
    assert_eq!(formats.numbers, "bin");
    assert_eq!(formats.columns[1].as_deref(), Some("udec"));
    app.handle(Command::Undo);
    assert!(
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .formats
            .columns[1]
            .is_none()
    );
    app.handle(Command::Redo);
    assert_eq!(
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .formats
            .get(),
        &formats
    );
    app.handle(Command::Table(
        panel,
        TableCommand::ResizeColumn {
            source_index: 1,
            width: 750.0,
        },
    ));
    app.handle(Command::Table(panel, TableCommand::ToggleSignalColumn(1)));

    let filter = volna_core::table::filter::ColumnFilter {
        query: ">= 0".into(),
        mode: volna_core::table::filter::FilterMode::Expression,
        ..Default::default()
    };
    app.handle(Command::Table(
        panel,
        TableCommand::SetFilter {
            source_index: 0,
            filter: Some(filter.clone()),
        },
    ));
    app.handle(Command::Table(panel, TableCommand::ToggleFilters));
    app.handle(Command::Table(panel, TableCommand::Search("0".into())));

    let saved = Workspace::capture(
        &app,
        volna_core::testing::paths("file:///tmp/trace.vtr"),
        None,
    )
    .unwrap();
    let bytes = saved.to_bytes().unwrap();
    fn contains_current_table(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(object) => {
                (object.get("kind").and_then(|value| value.as_str()) == Some("table")
                    && object.get("version").and_then(serde_json::Value::as_u64) == Some(10))
                    || object.values().any(contains_current_table)
            }
            serde_json::Value::Array(values) => values.iter().any(contains_current_table),
            _ => false,
        }
    }
    let raw: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(contains_current_table(&raw));
    let table = raw["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == "table")
        .unwrap();
    assert_eq!(table["filters_visible"], true);
    assert_eq!(table["filters"][0], serde_json::to_value(&filter).unwrap());
    let parsed = Workspace::parse(&bytes).unwrap();
    let plan = parsed
        .prepare(
            &app,
            "file:///tmp/trace.vtr",
            "file:///tmp/session.volna.json",
        )
        .unwrap();
    plan.commit(&mut app).unwrap();
    complete_pending(&mut app);
    let restored = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(matches!(restored.source, TableSource::Signals(_)));
    assert_eq!(restored.viewport.top, 0);
    assert_eq!(restored.active, None);
    assert_eq!(restored.widths[1], Some(750.0));
    assert_eq!(restored.search(), "0");
    assert_eq!(restored.filters[0], Some(filter));
    assert_eq!(restored.formats.get(), &formats);
    app.handle(Command::Table(panel, TableCommand::ToggleSignalColumn(1)));
    frame(&mut app, panel);
    assert_eq!(
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .layout
            .columns[1]
            .rect
            .width(),
        750.0
    );
}

#[test]
fn single_signal_table_ignores_out_of_range_rows_and_next_starts_at_the_first() {
    let session = fixture();
    let mut app = App::new();
    app.set_session(session.clone());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Var(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    let len = app.panels.get(panel).unwrap().kind.table().unwrap().len();
    assert!(len > 1);
    let now = Instant::now();
    app.handle_at(Command::Table(panel, TableCommand::GoTo(len + 3)), now);
    app.handle_at(Command::Table(panel, TableCommand::Select(len)), now);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.active, None);
    assert_eq!(table.row_time(len), None);

    app.handle_at(
        Command::Table(
            panel,
            TableCommand::Navigate {
                direction: volna_core::table::RowNavigation::Next,
                extend: false,
            },
        ),
        now,
    );
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.active_ordinal(), Some(0));
}

#[test]
fn attribute_layout_roundtrips_hidden_keys_widths_order_and_undo() {
    let mut app = App::new();
    app.set_session(fixture());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    let key = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .loaded_generator()
        .unwrap()
        .attribute_catalogue()
        .iter()
        .find(|a| a.key != "vtr.label")
        .unwrap()
        .key
        .clone();
    let attribute = TransactionColumn::Attribute(key);
    app.handle(Command::Table(
        panel,
        TableCommand::ToggleTransactionColumn(attribute.clone()),
    ));
    app.handle(Command::Table(
        panel,
        TableCommand::ResizeColumn {
            source_index: 7,
            width: 257.0,
        },
    ));
    app.handle(Command::Table(
        panel,
        TableCommand::MoveColumn {
            source_index: 7,
            before: Some(4),
        },
    ));
    app.handle(Command::Table(
        panel,
        TableCommand::ToggleTransactionColumn(attribute.clone()),
    ));
    let expected = app
        .panels
        .get(panel)
        .unwrap()
        .kind
        .table()
        .unwrap()
        .columns
        .get()
        .clone();
    let bytes = Workspace::capture(
        &app,
        volna_core::testing::paths("file:///tmp/trace.vtr"),
        None,
    )
    .unwrap()
    .to_bytes()
    .unwrap();
    let saved = Workspace::parse(&bytes).unwrap();
    saved
        .prepare(
            &app,
            "file:///tmp/trace.vtr",
            "file:///tmp/session.volna.json",
        )
        .unwrap()
        .commit(&mut app)
        .unwrap();
    complete_pending(&mut app);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.columns.get(), &expected);
    assert_eq!(table.widths[7], Some(257.0));
    app.handle(Command::Table(
        panel,
        TableCommand::ToggleTransactionColumn(attribute.clone()),
    ));
    app.handle(Command::Undo);
    assert!(
        !app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .columns
            .transaction_visible(attribute.clone())
    );
    app.handle(Command::Redo);
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert!(table.columns.transaction_visible(attribute));
    assert_eq!(table.layout.columns[1].source_index, 7);
    assert_eq!(table.layout.columns[1].rect.width(), 257.0);
    app.handle(Command::Table(panel, TableCommand::ResetColumns));
    app.handle(Command::Undo);
    frame(&mut app, panel);
    assert_eq!(
        app.panels.get(panel).unwrap().kind.table().unwrap().widths[7],
        Some(257.0)
    );
}

#[test]
fn transaction_attribute_shortcut_reuses_a_table_and_never_toggles_it_off() {
    let mut app = App::new();
    app.set_session(fixture());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let table_panel = app.panels.focused_id();
    complete_pending(&mut app);
    app.handle(Command::Table(table_panel, TableCommand::Select(0)));
    app.handle(Command::ShowTransaction { from: table_panel });
    let inspector = app
        .panels
        .iter()
        .find(|p| p.kind.transaction().is_some())
        .unwrap()
        .id;
    for _ in 0..2 {
        app.handle(Command::ShowAttributeColumn {
            from: inspector,
            key: "status".into(),
        });
        assert_eq!(app.panels.focused_id(), table_panel);
        assert_eq!(
            app.panels
                .iter()
                .filter(|p| p.kind.table().is_some())
                .count(),
            1
        );
        let table = app.panels.get(table_panel).unwrap().kind.table().unwrap();
        assert!(
            table
                .columns
                .transaction_visible(TransactionColumn::Attribute("status".into()))
        );
        assert!(table.columns.transaction_visible(TransactionColumn::Status));
    }
    app.handle(Command::Panels(volna_core::panels::PanelsCommand::Close(
        table_panel,
    )));
    app.handle(Command::ShowAttributeColumn {
        from: inspector,
        key: "vtr.label".into(),
    });
    complete_pending(&mut app);
    let table = app
        .panels
        .focused()
        .kind
        .table()
        .expect("opens a table from details");
    assert!(table.columns.transaction_visible(TransactionColumn::Label));
    assert_eq!(table.columns.len(), 7);
}

fn open_logs(app: &mut App) -> volna_core::panels::PanelId {
    app.set_session(log_fixture());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(app);
    frame(app, panel);
    panel
}

fn click_log_row(
    app: &mut App,
    panel: volna_core::panels::PanelId,
    row: u64,
    modifiers: volna_core::geometry::Modifiers,
) {
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    let position = volna_core::geometry::point(
        table.layout.body.left() + 12.0,
        table.layout.body.top() + (row as f32 + 0.5) * table.layout.row_height,
    );
    app.handle(Command::Pointer(
        panel,
        volna_core::wave::PointerEvent::Down {
            position,
            button: volna_core::geometry::MouseButton::Left,
            modifiers,
        },
    ));
    app.handle(Command::Pointer(panel, volna_core::wave::PointerEvent::Up));
}

#[test]
fn mouse_ranges_toggles_and_shared_navigation_keep_copy_selection_independent() {
    use volna_core::geometry::Modifiers;
    let mut app = App::new();
    let panel = open_logs(&mut app);
    click_log_row(&mut app, panel, 0, Modifiers::default());
    click_log_row(
        &mut app,
        panel,
        2,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    );
    let toggle = Modifiers {
        control: true,
        platform: true,
        ..Modifiers::default()
    };
    click_log_row(&mut app, panel, 1, toggle);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.selection_count(), 2);
    assert_eq!(table.active_ordinal(), Some(1));
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n10\twarn (3)\tmessage: zebra\n30\terror (4)\tmessage: omega"
    );
    let track = table.source.generator_track().unwrap();
    let id = table.loaded_generator().unwrap().transactions()[2].id;
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    app.handle(Command::SelectTransaction {
        panel: pipeline,
        track,
        id,
        cursor: None,
    });
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    let rows: Vec<_> = table.accessible_rows().collect();
    assert!(rows[2].active);
    assert!(rows[0].selected && rows[2].selected);
    assert!(!rows[1].selected && !rows[1].active);
    assert_eq!(table.selection_count(), 2);
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n10\twarn (3)\tmessage: zebra\n30\terror (4)\tmessage: omega"
    );
    click_log_row(&mut app, panel, 0, toggle);
    click_log_row(&mut app, panel, 2, toggle);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.selection_count(), 0);
    assert_eq!(table.active_ordinal(), Some(2));
    assert!(table.copy_tsv().is_err());
}

#[test]
fn copy_selection_follows_row_identity_through_sorting_and_filtering() {
    use volna_core::table::filter::{ColumnFilter, FilterMode};
    let mut app = App::new();
    let panel = open_logs(&mut app);
    app.handle(Command::Table(panel, TableCommand::Select(0)));
    app.handle(Command::Table(panel, TableCommand::ExtendTo(1)));
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    let message = table.layout.columns[2].source_index;
    let time = table.layout.columns[0].source_index;
    app.handle(Command::Table(panel, TableCommand::SortColumn(message)));
    finish_query(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n20\tinfo (2)\tmessage: alpha\n10\twarn (3)\tmessage: zebra"
    );
    app.handle(Command::Table(
        panel,
        TableCommand::SetFilter {
            source_index: time,
            filter: Some(ColumnFilter {
                mode: FilterMode::Expression,
                query: "> 10".into(),
                ..ColumnFilter::default()
            }),
        },
    ));
    finish_query(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.selection_count(), 2);
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n20\tinfo (2)\tmessage: alpha"
    );
    app.handle(Command::Table(panel, TableCommand::ToggleRow(1)));
    app.handle(Command::Table(panel, TableCommand::ClearFilters));
    finish_query(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n20\tinfo (2)\tmessage: alpha\n30\terror (4)\tmessage: omega\n10\twarn (3)\tmessage: zebra"
    );
    app.handle(Command::Table(panel, TableCommand::Select(0)));
    app.handle(Command::Table(panel, TableCommand::ExtendTo(2)));
    app.handle(Command::Table(panel, TableCommand::ExtendTo(1)));
    app.handle(Command::Table(panel, TableCommand::SortColumn(time)));
    finish_query(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(
        table.copy_tsv().unwrap(),
        "Time\tSeverity\tMessage\n20\tinfo (2)\tmessage: alpha\n30\terror (4)\tmessage: omega"
    );
}

#[test]
fn shared_descriptions_sort_stably_and_filter_without_expanding_the_graph() {
    use vtr::{Attribute, Recorder, SourceOptions, Status, Value, Writer};
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let description = writer.intern("description").unwrap();
    let prefix_key = writer.intern("prefix").unwrap();
    let rank_key = writer.intern("rank").unwrap();
    let mut prefix = writer
        .intern_value(Value::Text("shared leaf".into()))
        .unwrap();
    for _ in 0..64 {
        prefix = writer
            .intern_value(Value::List(vec![Value::Ref(prefix); 2]))
            .unwrap();
    }
    let ranks = [
        f64::from_bits(0x7ff8_0000_0000_0002),
        0.0,
        f64::NEG_INFINITY,
        -0.0,
        f64::from_bits(0x7ff8_0000_0000_0001),
        f64::INFINITY,
        1.0,
    ];
    let descriptions: Vec<_> = ranks
        .iter()
        .map(|rank| {
            writer
                .intern_value(Value::Map(vec![
                    Attribute {
                        key: prefix_key,
                        value: Value::Ref(prefix),
                    },
                    Attribute {
                        key: rank_key,
                        value: Value::F64(*rank),
                    },
                ]))
                .unwrap()
        })
        .collect();
    let source = writer
        .transactions::<()>(SourceOptions::new("instructions", None), "INSTRUCTION")
        .unwrap();
    for time in 0..64 {
        let tx = writer.begin_at(source, time, &(), None).unwrap();
        writer
            .attribute(
                tx.owner(),
                description,
                Value::Ref(descriptions[time as usize % ranks.len()]),
            )
            .unwrap();
        writer.end_at(tx, time + 1, Status::Ok).unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    let attribute = TransactionColumn::Attribute("attributes.description".into());
    app.handle(Command::Table(
        panel,
        TableCommand::ShowTransactionColumn(attribute.clone()),
    ));
    frame(&mut app, panel);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    let column = table
        .layout
        .columns
        .iter()
        .find(|column| table.transaction_column(column.source_index) == Some(&attribute))
        .unwrap()
        .source_index;
    // Input positions 2, 3, 1, 6, 5, 4, 0 correspond to the recorded total float order.
    let order = [2, 3, 1, 6, 5, 4, 0];
    for descending in [false, true] {
        app.handle(Command::Table(panel, TableCommand::SortColumn(column)));
        finish_query(&mut app, panel);
        let table = app.panels.get(panel).unwrap().kind.table().unwrap();
        let mut ordered = order.to_vec();
        if descending {
            ordered.reverse();
        }
        let expected: Vec<_> = ordered
            .into_iter()
            .flat_map(|rank| (0..64u64).filter(move |time| *time as usize % ranks.len() == rank))
            .map(Some)
            .collect();
        assert_eq!(
            (0..table.len())
                .map(|row| table.row_time(row))
                .collect::<Vec<_>>(),
            expected
        );
    }
    for (query, expected) in [("absent leaf", 0), ("shared leaf", 64), ("rank", 64)] {
        app.handle(Command::Table(
            panel,
            TableCommand::SetFilter {
                source_index: column,
                filter: Some(volna_core::table::filter::ColumnFilter {
                    query: query.into(),
                    ..Default::default()
                }),
            },
        ));
        finish_query(&mut app, panel);
        assert_eq!(
            app.panels.get(panel).unwrap().kind.table().unwrap().len(),
            expected
        );
    }
}

#[test]
fn opening_pipeline_keeps_filtered_and_sorted_table_selection_and_reveals_nested_activity() {
    use vtr::{Recorder, SourceOptions, Status, Writer};
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<u64>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let queue = writer
        .stages::<()>(SourceOptions::new("queue", None))
        .unwrap();
    let lane = writer.intern("lane").unwrap();
    let run = writer.intern("run").unwrap();
    let key = writer.intern("vtr.label").unwrap();
    let mut last = None;
    for (time, label) in [(0, "zulu"), (5, "target gamma"), (10, "target alpha")] {
        let tx = writer.begin_at(work, time, &time, None).unwrap();
        writer
            .attribute(tx.owner(), key, vtr::Value::Text(label.into()))
            .unwrap();
        let stage = writer.begin_stage_at(queue, tx.owner(), time, &()).unwrap();
        writer.end_stage_at(stage, time + 1).unwrap();
        writer
            .embedded_stage(tx.owner(), time + 1, run, lane, Some(time + 2), vec![])
            .unwrap();
        writer.end_at(tx, time + 3, Status::Ok).unwrap();
        last = Some(tx.id());
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let panel = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, panel);
    app.handle(Command::Table(panel, TableCommand::Search("target".into())));
    app.handle(Command::Table(panel, TableCommand::SortColumn(0)));
    finish_query(&mut app, panel);
    app.handle(Command::Table(panel, TableCommand::Select(0)));
    let selected = app.doc.selection().unwrap();
    assert_eq!(Some(selected.id.0), last);
    let copied = |app: &App| {
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .copy_tsv()
            .unwrap()
    };
    let before = copied(&app);
    assert!(before.contains("alpha"));
    app.handle(Command::OpenPipeline {
        track: selected.track,
    });
    assert_eq!(copied(&app), before);
    complete_pending(&mut app);
    let table = app.panels.get(panel).unwrap().kind.table().unwrap();
    assert_eq!(table.len(), 2);
    assert!(!table.querying());
    assert_eq!(table.active_ordinal(), Some(0));
    assert_eq!(copied(&app), before);
    finish_query(&mut app, panel);
    let generator = app.doc.resident_generator(selected.track).unwrap();
    let tx = generator.transaction(selected.id).unwrap();
    assert_eq!(
        tx.stages
            .iter()
            .map(|stage| stage.name.as_str())
            .collect::<Vec<_>>(),
        ["queue", "run"]
    );
    assert_eq!(copied(&app), before);
    assert_eq!(
        app.panels
            .get(panel)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .active_ordinal(),
        Some(0)
    );
}

#[test]
fn at_cursor_inspects_a_transaction_selected_in_a_standalone_table() {
    use volna_core::panels::PanelsCommand;
    let session = fixture();
    let track = session
        .tracks()
        .iter()
        .find(|t| t.path.join(".") == "soc.l2.bus.read")
        .unwrap()
        .id;
    let generator = session
        .hierarchy()
        .generators()
        .iter()
        .position(|g| g.track == track)
        .unwrap();
    let mut app = App::new();
    app.set_session(session);
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(generator)]),
        clicked: None,
    });
    let table = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, table);
    app.handle(Command::Table(table, TableCommand::Select(0)));
    let selected = app.doc.selection().unwrap();
    app.handle(Command::Panels(PanelsCommand::ToggleBottomDock));
    complete_pending(&mut app);
    let list = app
        .cursor_records_panel()
        .ready()
        .expect("At cursor must finish loading");
    assert_eq!(list.track, selected.track);
    assert_eq!(
        list.page(0..list.count)[list.selected_rank.unwrap()].id,
        selected.id
    );
}

fn payload_table() -> (
    App,
    volna_core::panels::PanelId,
    volna_trace::remote::memory::MemoryBudget,
) {
    use vtr::{Recorder, SourceOptions, Status, Writer};
    let file = tempfile::Builder::new().suffix(".vtr").tempfile().unwrap();
    let mut writer = Writer::create(file.path()).unwrap();
    let work = writer
        .transactions::<String>(SourceOptions::new("work", None), "WORK")
        .unwrap();
    let payload = "x".repeat(64 * 1024);
    for time in 0..128 {
        let tx = writer.begin_at(work, time, &payload, None).unwrap();
        writer.end_at(tx, time + 1, Status::Ok).unwrap();
    }
    writer.close().unwrap();
    let mut app = App::new();
    app.set_session(OpenSpec::Path(file.path().into()).open().unwrap());
    app.handle(Command::OpenTable {
        selected: a_all(vec![Member::Generator(0)]),
        clicked: None,
    });
    let table = app.panels.focused_id();
    complete_pending(&mut app);
    frame(&mut app, table);
    let budget = app
        .doc
        .session(TraceId::A)
        .unwrap()
        .memory_budget()
        .unwrap();
    (app, table, budget)
}

#[test]
fn pipeline_and_a_sorted_table_share_one_payload_under_a_tight_budget() {
    let (mut app, table, budget) = payload_table();
    app.handle(Command::Table(table, TableCommand::Search("ok".into())));
    app.handle(Command::Table(table, TableCommand::SortColumn(1)));
    finish_query(&mut app, table);
    app.handle(Command::Table(table, TableCommand::Select(0)));
    let selected = app.doc.selection().unwrap();
    app.handle(Command::Table(table, TableCommand::SortColumn(1)));
    finish_query(&mut app, table);
    let copied = |app: &App| {
        app.panels
            .get(table)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .copy_tsv()
            .unwrap()
    };
    let before = copied(&app);
    app.handle(Command::OpenPipeline {
        track: selected.track,
    });
    let pipeline = app.panels.focused_id();
    budget.set_limit(16 << 20);
    complete_pending(&mut app);
    assert!(matches!(
        app.panels.pipeline(pipeline).unwrap().rows(&app.doc),
        volna_core::pipeline::Rows::Ready(_)
    ));
    assert_eq!(
        app.panels.get(table).unwrap().kind.table().unwrap().len(),
        128
    );
    assert_eq!(copied(&app), before);
}

#[test]
fn a_shared_payload_still_counts_toward_the_pipeline_object_limit() {
    use volna_core::pipeline::Rows;
    let (mut app, table, budget) = payload_table();
    app.handle(Command::Table(table, TableCommand::Select(0)));
    let track = app.doc.selection().unwrap().track;
    budget.set_object_limit(4 << 20);
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    complete_pending(&mut app);
    assert!(matches!(
        app.panels.pipeline(pipeline).unwrap().rows(&app.doc),
        Rows::Failed(message) if message.contains("object size limit")
    ));
    assert_eq!(
        app.panels.get(table).unwrap().kind.table().unwrap().len(),
        128
    );
    budget.set_object_limit(16 << 20);
    assert!(
        app.panels
            .pipeline_mut(pipeline)
            .unwrap()
            .retry(&mut app.doc)
    );
    complete_pending(&mut app);
    assert!(matches!(
        app.panels.pipeline(pipeline).unwrap().rows(&app.doc),
        Rows::Ready(_)
    ));
}

#[test]
fn closing_the_table_after_a_refused_upgrade_frees_room_for_pipeline_retry() {
    use volna_core::{panels::PanelsCommand, pipeline::Rows};
    let (mut app, table, budget) = payload_table();
    app.handle(Command::Table(table, TableCommand::Select(0)));
    let track = app.doc.selection().unwrap().track;
    app.handle(Command::OpenPipeline { track });
    let pipeline = app.panels.focused_id();
    // The track fits after releasing the Table panel and its rows.
    budget.set_limit(budget.used());
    complete_pending(&mut app);
    assert!(
        matches!(app.panels.pipeline(pipeline).unwrap().rows(&app.doc), Rows::Failed(message) if message.contains("memory budget"))
    );
    assert_eq!(
        app.panels.get(table).unwrap().kind.table().unwrap().len(),
        128
    );
    app.handle(Command::Panels(PanelsCommand::Close(table)));
    assert!(
        app.panels
            .pipeline_mut(pipeline)
            .unwrap()
            .retry(&mut app.doc)
    );
    complete_pending(&mut app);
    assert!(matches!(
        app.panels.pipeline(pipeline).unwrap().rows(&app.doc),
        Rows::Ready(_)
    ));
}

#[test]
fn retrying_a_shared_signal_from_the_table_recovers_both_views() {
    use volna_core::session::LoadResult;
    let mut app = App::new();
    app.set_session(fixture());
    complete_pending(&mut app);
    app.handle(Command::AddVars(a_all([0])));
    let waves = app.panels.focused_id();
    let pending = app.take_requests();
    app.handle(Command::OpenTable {
        selected: a_all([Member::Var(0)]),
        clicked: None,
    });
    let table = app.panels.focused_id();
    for request in pending {
        app.deliver(request.fail(anyhow::anyhow!("read interrupted")));
    }
    assert!(matches!(
        app.panels.get(table).unwrap().kind.table().unwrap().state,
        TableState::Failed(_)
    ));
    assert_eq!(app.panels.waves(waves).unwrap().loaded_count(), 0);

    app.handle(Command::Table(table, TableCommand::Retry));
    assert!(
        app.panels
            .waves(waves)
            .unwrap()
            .signal(0)
            .unwrap()
            .error
            .is_none()
    );
    let mut decoded = 0;
    for request in app.take_requests() {
        let result = request.perform();
        if let LoadResult::Signals { results, .. } = &result {
            decoded += results.len();
        }
        app.deliver(result);
    }
    assert_eq!(decoded, 1);
    complete_pending(&mut app);
    assert!(
        !app.panels
            .get(table)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .is_empty()
    );
    assert_eq!(app.panels.waves(waves).unwrap().loaded_count(), 1);
}

#[test]
fn a_table_keeps_a_waveform_resident_until_the_last_view_closes() {
    use volna_core::panels::PanelsCommand;
    let mut app = App::new();
    app.set_session(fixture());
    complete_pending(&mut app);
    app.handle(Command::AddVars(a_all([0])));
    let waves = app.panels.focused_id();
    app.handle(Command::OpenTable {
        selected: a_all([Member::Var(0)]),
        clicked: None,
    });
    let table = app.panels.focused_id();
    app.handle(Command::Panels(PanelsCommand::Close(waves)));
    complete_pending(&mut app);
    assert!(
        !app.panels
            .get(table)
            .unwrap()
            .kind
            .table()
            .unwrap()
            .is_empty()
    );

    app.handle(Command::AddVars(a_all([0])));
    let reopened = app.panels.focused_id();
    assert_eq!(app.panels.focused_waves().unwrap().loaded_count(), 1);
    app.handle(Command::Panels(PanelsCommand::Close(table)));
    assert_eq!(app.panels.focused_waves().unwrap().loaded_count(), 1);
    app.handle(Command::Panels(PanelsCommand::Close(reopened)));

    app.handle(Command::AddVars(a_all([0])));
    assert_eq!(app.panels.focused_waves().unwrap().loaded_count(), 0);
    complete_pending(&mut app);
    assert_eq!(app.panels.focused_waves().unwrap().loaded_count(), 1);
}
