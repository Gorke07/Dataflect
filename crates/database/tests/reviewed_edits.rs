use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use database::{
    BrowseRequest, EditError, EditValue, Relation, RelationKind, RowEdit, sqlite_apply_edits, sqlite_edit_capabilities, sqlite_inspectable_relation_page,
    sqlite_plan_edits,
};
use rusqlite::Connection;

struct Fixture {
    _directory: tempfile::TempDir,
    path: PathBuf,
    connection: Connection,
}

impl Fixture {
    fn new(schema: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("database.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(schema).unwrap();
        Self { _directory: directory, path, connection }
    }

    /// Closes the connection and returns what keeps the file alive. Windows cannot rename a file that a connection holds open.
    fn release(self) -> (tempfile::TempDir, PathBuf) {
        let Self { _directory, path, connection } = self;
        drop(connection);
        (_directory, path)
    }

    fn original(&self, relation: &Relation, row: usize) -> BTreeMap<String, EditValue> {
        let snapshot = sqlite_inspectable_relation_page(&self.path, relation, &BrowseRequest::default()).unwrap();
        snapshot.preview.columns.iter().enumerate().map(|(column, name)| (name.clone(), EditValue::from_preview(&snapshot, row, column).unwrap())).collect()
    }
}

fn table(name: &str) -> Relation {
    Relation { name: name.into(), kind: RelationKind::Table }
}

fn text(value: &str) -> EditValue {
    EditValue::Text(value.into())
}

fn update(original: BTreeMap<String, EditValue>, column: &str, value: EditValue) -> RowEdit {
    RowEdit::Update { original, column: column.into(), value }
}

#[test]
fn composite_without_rowid_guards_preserve_exact_blobs_and_storage_classes() {
    let fixture = Fixture::new(
        "CREATE TABLE records(
            region TEXT COLLATE NOCASE NOT NULL, item INTEGER NOT NULL, payload BLOB, measurement, label TEXT,
            PRIMARY KEY(item, region)
         ) WITHOUT ROWID;
         INSERT INTO records VALUES('North', 7, zeroblob(256), 1, 'old');
         INSERT INTO records VALUES('South', 7, x'ff00', 1, 'other');",
    );
    let relation = table("records");
    let capabilities = sqlite_edit_capabilities(&fixture.path, &relation).unwrap();
    assert!(capabilities.has_primary_key());
    let original = fixture.original(&relation, 0);
    assert!(matches!(original.get("payload"), Some(EditValue::Blob(bytes)) if bytes.as_slice() == [0; 256]));
    assert!(matches!(original.get("measurement"), Some(EditValue::Integer(1))));

    let review = sqlite_plan_edits(&fixture.path, &relation, &[update(original, "label", text("new"))]).unwrap();
    assert_eq!(review.statements().len(), 1);
    assert!(review.statements()[0].guard.is_some());
    assert_eq!(sqlite_apply_edits(&fixture.path, &review).unwrap(), 1);

    let stored = |region| {
        fixture
            .connection
            .query_row("SELECT label,payload FROM records WHERE region=?1", [region], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)))
            .unwrap()
    };
    assert_eq!(stored("North"), ("new".into(), vec![0; 256]));
    assert_eq!(stored("South"), ("other".into(), vec![255, 0]));

    let review = sqlite_plan_edits(&fixture.path, &relation, &[update(fixture.original(&relation, 0), "measurement", EditValue::Integer(2))]).unwrap();
    fixture.connection.execute("UPDATE records SET measurement=CAST(1 AS REAL) WHERE region='North'", []).unwrap();
    assert!(matches!(sqlite_apply_edits(&fixture.path, &review), Err(EditError::ChangedRow)));
    assert_eq!(stored("North"), ("new".into(), vec![0; 256]));
    let storage_class: String = fixture.connection.query_row("SELECT typeof(measurement) FROM records WHERE region='North'", [], |row| row.get(0)).unwrap();
    assert_eq!(storage_class, "real");

    let review = sqlite_plan_edits(&fixture.path, &relation, &[update(fixture.original(&relation, 0), "label", text("must still roll back"))]).unwrap();
    fixture.connection.execute("UPDATE records SET region='north' WHERE region='North'", []).unwrap();
    assert!(matches!(sqlite_apply_edits(&fixture.path, &review), Err(EditError::ChangedRow)));
    assert_eq!(review.first_conflict().unwrap().unwrap().current, database::ConflictRow::Unavailable);
    assert_eq!(stored("north"), ("new".into(), vec![0; 256]));
}

#[test]
fn keyless_table_accepts_inserts_with_defaults_null_and_binary_but_refuses_row_edits() {
    let fixture = Fixture::new(
        "CREATE TABLE logs(
            label TEXT NOT NULL DEFAULT 'default label',
            note TEXT DEFAULT 'default note',
            payload BLOB DEFAULT (x'ff00')
         );",
    );
    let relation = table("logs");
    assert!(!sqlite_edit_capabilities(&fixture.path, &relation).unwrap().has_primary_key());
    let drafts = [
        RowEdit::Insert { values: BTreeMap::new() },
        RowEdit::Insert { values: BTreeMap::from([("note".into(), EditValue::Null), ("payload".into(), EditValue::Blob(vec![0, 128, 255]))]) },
    ];
    let review = sqlite_plan_edits(&fixture.path, &relation, &drafts).unwrap();
    assert_eq!(review.statements().len(), 2);
    assert_eq!(fixture.connection.query_row("SELECT count(*) FROM logs", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(sqlite_apply_edits(&fixture.path, &review).unwrap(), 2);

    let mut query = fixture.connection.prepare("SELECT label,note,payload FROM logs ORDER BY rowid").unwrap();
    let rows = query
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Vec<u8>>(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, [("default label".into(), Some("default note".into()), vec![255, 0]), ("default label".into(), None, vec![0, 128, 255])]);
    let original = fixture.original(&relation, 0);
    assert!(sqlite_plan_edits(&fixture.path, &relation, &[update(original.clone(), "label", text("unsafe"))]).is_err());
    assert!(sqlite_plan_edits(&fixture.path, &relation, &[RowEdit::Delete { original }]).is_err());
}

#[test]
fn late_unique_conflict_rolls_back_batch_and_cannot_replace_an_unreviewed_row() {
    let fixture = Fixture::new(
        "CREATE TABLE records(id INTEGER PRIMARY KEY, label TEXT NOT NULL UNIQUE ON CONFLICT REPLACE);
         INSERT INTO records VALUES(1,'one'),(2,'two');",
    );
    let relation = table("records");
    let drafts = [
        update(fixture.original(&relation, 0), "label", text("changed")),
        RowEdit::Insert { values: BTreeMap::from([("id".into(), EditValue::Integer(3)), ("label".into(), text("two"))]) },
    ];
    let review = sqlite_plan_edits(&fixture.path, &relation, &drafts).unwrap();
    assert!(sqlite_apply_edits(&fixture.path, &review).is_err());
    let stored: String = fixture
        .connection
        .query_row("SELECT group_concat(id || ':' || label, ',') FROM (SELECT id,label FROM records ORDER BY id)", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, "1:one,2:two");
}

#[test]
fn newly_added_trigger_invalidates_review_and_inbound_fk_prevents_cascading_delete() {
    let fixture = Fixture::new(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parents(id INTEGER PRIMARY KEY, label TEXT);
         CREATE TABLE audit(value TEXT);
         INSERT INTO parents VALUES(1,'intact');",
    );
    let relation = table("parents");
    let review = sqlite_plan_edits(&fixture.path, &relation, &[update(fixture.original(&relation, 0), "label", text("must not apply"))]).unwrap();
    fixture.connection.execute_batch("CREATE TRIGGER record_change AFTER UPDATE ON parents BEGIN INSERT INTO audit VALUES(NEW.label); END;").unwrap();
    assert!(sqlite_edit_capabilities(&fixture.path, &relation).is_err());
    assert!(sqlite_apply_edits(&fixture.path, &review).is_err());
    let audit_count: i64 = fixture.connection.query_row("SELECT count(*) FROM audit", [], |row| row.get(0)).unwrap();
    assert_eq!(audit_count, 0);

    fixture
        .connection
        .execute_batch(
            "DROP TRIGGER record_change;
             CREATE TABLE children(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parents(id) ON DELETE CASCADE);
             INSERT INTO children VALUES(1,1);",
        )
        .unwrap();
    let delete = RowEdit::Delete { original: fixture.original(&relation, 0) };
    assert!(sqlite_plan_edits(&fixture.path, &relation, &[delete]).is_err());
    let parent: String = fixture.connection.query_row("SELECT label FROM parents WHERE id=1", [], |row| row.get(0)).unwrap();
    assert_eq!(parent, "intact");
    assert_eq!(fixture.connection.query_row("SELECT count(*) FROM children", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
}

#[test]
fn reviewed_child_inserts_enforce_foreign_keys_and_roll_back_on_late_violation() {
    let fixture = Fixture::new(
        "CREATE TABLE parents(id INTEGER PRIMARY KEY);
         CREATE TABLE children(id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parents(id));
         INSERT INTO parents VALUES(1);",
    );
    let relation = table("children");
    let child = |id, parent_id| RowEdit::Insert {
        values: BTreeMap::from([("id".into(), EditValue::Integer(id)), ("parent_id".into(), EditValue::Integer(parent_id))]),
    };
    let review = sqlite_plan_edits(&fixture.path, &relation, &[child(1, 1), child(2, 99)]).unwrap();
    assert!(sqlite_apply_edits(&fixture.path, &review).is_err());
    let count = || fixture.connection.query_row("SELECT count(*) FROM children", [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(count(), 0);

    let review = sqlite_plan_edits(&fixture.path, &relation, &[child(1, 1)]).unwrap();
    assert_eq!(sqlite_apply_edits(&fixture.path, &review).unwrap(), 1);
    assert_eq!(count(), 1);
}

#[test]
fn review_rejects_schema_change_and_a_byte_identical_replacement_file() {
    let fixture = Fixture::new("CREATE TABLE records(id INTEGER PRIMARY KEY,label TEXT); INSERT INTO records VALUES(1,'original');");
    let relation = table("records");
    let edit = || update(fixture.original(&relation, 0), "label", text("changed"));
    let review = sqlite_plan_edits(&fixture.path, &relation, &[edit()]).unwrap();
    fixture.connection.execute("ALTER TABLE records ADD COLUMN note TEXT DEFAULT 'new'", []).unwrap();
    assert!(sqlite_apply_edits(&fixture.path, &review).is_err());

    let review = sqlite_plan_edits(&fixture.path, &relation, &[edit()]).unwrap();
    let (_directory, path) = fixture.release();
    let copy = path.with_extension("copy");
    fs::copy(&path, &copy).unwrap();
    let original = path.with_extension("old");
    fs::rename(&path, &original).unwrap();
    fs::rename(copy, &path).unwrap();
    assert!(sqlite_apply_edits(&path, &review).is_err());
    for path in [&path, &original] {
        let connection = Connection::open(path).unwrap();
        let stored: String = connection.query_row("SELECT label FROM records WHERE id=1", [], |row| row.get(0)).unwrap();
        assert_eq!(stored, "original");
    }
}
