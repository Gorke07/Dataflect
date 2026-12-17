use super::*;
use gpui::{Modifiers, TestAppContext, VisualTestContext};
use rusqlite::Connection;

const MAP_ACTIONS: [&str; 7] = [
    "sqlite-import-map-0",
    "sqlite-import-map-1",
    "sqlite-import-map-2",
    "sqlite-import-map-3",
    "sqlite-import-map-4",
    "sqlite-import-map-5",
    "sqlite-import-map-6",
];

const CSV_MAPPING: [&str; 6] = ["code", "amount", "label", "id", "note", "units"];
const JSONL_MAPPING: [&str; 7] = ["payload", "label", "note", "amount", "id", "code", "units"];

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn choose_sqlite_import_file(cx: &mut VisualTestContext, path: &Path, columns: &[&str]) {
    click(cx, "sqlite-data-actions");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_path_selection(Some(vec![path.to_owned()]));
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-import-panel").is_some());
    for (&selector, &column) in MAP_ACTIONS.iter().zip(columns) {
        click(cx, selector);
        cx.simulate_input(column);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    }
    click(cx, "sqlite-import-review");
    assert!(cx.debug_bounds("sqlite-import-sample").is_some(), "the complete mapping should produce a reviewed import");
}

fn confirm_sqlite_import(cx: &mut VisualTestContext) {
    click(cx, "sqlite-import-apply");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
}

fn ids(db: &Connection) -> Vec<i64> {
    db.prepare("SELECT id FROM import_items ORDER BY id").unwrap().query_map([], |row| row.get(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
}

#[gpui::test]
fn native_sqlite_import_rejects_replaced_open_database_until_reopened(cx: &mut TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let selected = fixture.path().join("selected.sqlite");
    let original = fixture.path().join("original.sqlite");
    let csv = fixture.path().join("source.csv");
    let create = |path: &Path, id| {
        let db = Connection::open(path).unwrap();
        db.execute_batch("CREATE TABLE import_items(id INTEGER PRIMARY KEY, name TEXT NOT NULL)").unwrap();
        db.execute("INSERT INTO import_items VALUES (?1, 'seed')", [id]).unwrap();
    };
    create(&selected, 1_i64);
    std::fs::write(&csv, "id,name\n2,import\n").unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let open_table = |cx: &mut VisualTestContext| {
        click(cx, "sqlite-open");
        cx.simulate_path_selection(Some(vec![selected.clone()]));
        cx.run_until_parked();
        click(cx, "sqlite-relation-0");
    };
    open_table(cx);
    click(cx, "sqlite-data-actions");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    std::fs::rename(&selected, &original).unwrap();
    create(&selected, 99);
    cx.simulate_path_selection(Some(vec![csv.clone()]));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.sqlite_import.is_none(), "the replacement must not reach the mapping step");
        assert_eq!(page.error.as_deref(), Some("The SQLite file changed. Open it again."));
    });

    open_table(cx);
    click(cx, "sqlite-data-actions");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_path_selection(Some(vec![csv]));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| matches!(page.sqlite_import.as_ref().map(|flow| &flow.phase), Some(Phase::Mapping))));
    assert_eq!(ids(&Connection::open(&original).unwrap()), [1]);
    assert_eq!(ids(&Connection::open(&selected).unwrap()), [99]);
}

#[gpui::test]
fn native_sqlite_import_mapping_and_review_are_keyboard_reachable(cx: &mut TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let sqlite_path = fixture.path().join("keyboard.sqlite");
    let db = Connection::open(&sqlite_path).unwrap();
    db.execute_batch("CREATE TABLE import_items(id INTEGER PRIMARY KEY, name TEXT NOT NULL); INSERT INTO import_items VALUES (1, 'original');").unwrap();
    let csv_path = fixture.path().join("keyboard.csv");
    std::fs::write(&csv_path, "record,label\n2,second\n").unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![sqlite_path]));
    cx.run_until_parked();
    click(cx, "sqlite-relation-0");
    click(cx, "sqlite-data-actions");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_path_selection(Some(vec![csv_path]));
    cx.run_until_parked();
    let (mapping, review) = page.read_with(cx, |page, _| {
        let flow = page.sqlite_import.as_ref().unwrap();
        assert!(!flow.form.can_review());
        (flow.form.mapping_buttons.clone(), flow.form.next.clone())
    });
    let press = |cx: &mut VisualTestContext, keys| {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    };
    let focused = |cx: &mut VisualTestContext, handle: &FocusHandle| cx.update(|window, _| handle.is_focused(window));
    for _ in 0..16 {
        assert!(!focused(cx, &review), "incomplete mapping must skip Review");
        if focused(cx, &mapping[0]) {
            break;
        }
        press(cx, "tab");
    }
    assert!(focused(cx, &mapping[0]));
    press(cx, "space");
    assert!(page.read_with(cx, |page, _| page.inline_picker.is_some()));
    press(cx, "escape");
    assert!(page.read_with(cx, |page, _| page.inline_picker.is_none()));
    assert!(focused(cx, &mapping[0]));

    for (index, column) in ["id", "name"].into_iter().enumerate() {
        assert!(focused(cx, &mapping[index]));
        press(cx, "enter");
        cx.simulate_input(column);
        press(cx, "enter");
        assert!(focused(cx, &mapping[index]));
        if index == 0 {
            press(cx, "tab");
        }
    }
    for _ in 0..16 {
        if focused(cx, &review) {
            break;
        }
        press(cx, "shift-tab");
    }
    assert!(focused(cx, &review), "complete mapping must include Review in the focus order");
    press(cx, "enter");
    assert!(page.read_with(cx, |page, _| matches!(page.sqlite_import.as_ref().map(|flow| &flow.phase), Some(Phase::Reviewed(_)))));
    assert_eq!(ids(&db), [1], "keyboard review does not write to the database");
}

#[gpui::test]
fn native_sqlite_import_maps_reviews_and_applies_typed_csv_and_jsonl(cx: &mut TestAppContext) {
    let fixture = tempfile::tempdir().unwrap();
    let sqlite_path = fixture.path().join("fixture.sqlite");
    let db = Connection::open(&sqlite_path).unwrap();
    db.execute_batch(
        "CREATE TABLE import_items(
            id INTEGER PRIMARY KEY, label TEXT NOT NULL, note TEXT DEFAULT 'note default',
            units INTEGER NOT NULL, amount REAL NOT NULL, payload BLOB,
            flag TEXT NOT NULL DEFAULT 'server default', code TEXT NOT NULL UNIQUE ON CONFLICT REPLACE
        );
        INSERT INTO import_items(id,label,note,units,amount,code) VALUES(1,'seed',NULL,1,1.25,'seed-code');",
    )
    .unwrap();

    let csv_path = fixture.path().join("mapped.csv");
    std::fs::write(
        &csv_path,
        "unique_source,numeric_source,caption,record_number,memo,unit_count\n\
         csv-2,2.5,\"çağrı, \"\"quoted\"\"\n🌊\",2,\\N,7\n\
         csv-3,-12.125,empty text,3,\\E,8\n",
    )
    .unwrap();

    // Keep the JSON properties ordered by name so the mapping is the same for
    // either first-record order or a deterministic key order.
    let jsonl_path = fixture.path().join("mapped.jsonl");
    std::fs::write(
        &jsonl_path,
        concat!(
            r#"{"binary_data":{"$binary":"AP+A"},"caption":"json 🌊","memo":null,"numeric_source":0.125,"record_number":4,"unique_source":"json-4","unit_count":9007199254740993}"#,
            "\n",
            r#"{"binary_data":{"$binary":""},"caption":"empty blob","memo":"","numeric_source":7.25,"record_number":5,"unique_source":"json-5","unit_count":11}"#,
            "\n",
        ),
    )
    .unwrap();

    let late_conflict_path = fixture.path().join("late-conflict.csv");
    std::fs::write(
        &late_conflict_path,
        "unique_source,numeric_source,caption,record_number,memo,unit_count\n\
         would-insert,7.5,rollback this row,6,\\N,12\n\
         seed-code,8.75,must not replace the seed,7,\\N,13\n",
    )
    .unwrap();

    let stale_path = fixture.path().join("stale.csv");
    std::fs::write(
        &stale_path,
        "unique_source,numeric_source,caption,record_number,memo,unit_count\n\
         stale,10.5,must not cross schema drift,8,\\N,14\n",
    )
    .unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1160.), px(900.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let error = |cx: &VisualTestContext| page.read_with(cx, |page, _| page.error.clone());
    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![sqlite_path]));
    cx.run_until_parked();
    click(cx, "sqlite-relation-0");

    click(cx, "sqlite-data-actions");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_path_selection(None);
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-import-panel").is_none());
    assert_eq!(ids(&db), [1]);

    choose_sqlite_import_file(cx, &csv_path, &CSV_MAPPING);
    assert_eq!(ids(&db), [1]);
    std::fs::write(&csv_path, "replaced after review").unwrap();
    confirm_sqlite_import(cx);
    assert_eq!(ids(&db), [1, 2, 3]);
    let csv_text: (String, Option<String>, String) =
        db.query_row("SELECT label,note,flag FROM import_items WHERE id=2", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(csv_text, ("çağrı, \"quoted\"\n🌊".into(), None, "server default".into()));
    let csv_empty: (String, f64) = db.query_row("SELECT note,amount FROM import_items WHERE id=3", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(csv_empty, (String::new(), -12.125));

    choose_sqlite_import_file(cx, &jsonl_path, &JSONL_MAPPING);
    assert_eq!(ids(&db), [1, 2, 3]);
    confirm_sqlite_import(cx);
    assert_eq!(ids(&db), [1, 2, 3, 4, 5]);
    let json_typed: (i64, f64, Vec<u8>, String) = db
        .query_row("SELECT units,amount,payload,flag FROM import_items WHERE id=4", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .unwrap();
    assert_eq!(json_typed, (9_007_199_254_740_993, 0.125, vec![0, 255, 128], "server default".into()));
    let empty: (Vec<u8>, String) = db.query_row("SELECT payload,note FROM import_items WHERE id=5", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(empty, (Vec::<u8>::new(), String::new()));

    choose_sqlite_import_file(cx, &late_conflict_path, &CSV_MAPPING);
    confirm_sqlite_import(cx);
    assert_eq!(error(cx).as_deref(), Some("The destination rejected a row. The import was rolled back. Row 2."));
    assert_eq!(ids(&db), [1, 2, 3, 4, 5]);
    let seed: String = db.query_row("SELECT label FROM import_items WHERE id=1", [], |row| row.get(0)).unwrap();
    assert_eq!(seed, "seed");
    click(cx, "sqlite-import-close");

    choose_sqlite_import_file(cx, &stale_path, &CSV_MAPPING);
    db.execute("ALTER TABLE import_items ADD COLUMN changed_after_review INTEGER", []).unwrap();
    confirm_sqlite_import(cx);
    assert_eq!(error(cx).as_deref(), Some("The SQLite file or table changed. Choose the import file again."));
    assert_eq!(ids(&db), [1, 2, 3, 4, 5]);
}
