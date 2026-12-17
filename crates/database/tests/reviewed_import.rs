use std::fs;

use database::{
    ExportFormat, ImportDocument, QueryCancellation, Relation, RelationKind, SqliteImportError, SqliteImportMapping, sqlite_import_apply,
    sqlite_import_inspect, sqlite_import_preview,
};
use rusqlite::Connection;

#[test]
fn import_rejects_byte_identical_replacement_during_review_and_apply() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.sqlite");
    let moved = dir.path().join("original.sqlite");
    Connection::open(&target).unwrap().execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY); INSERT INTO items VALUES (1);").unwrap();
    let relation = Relation { name: "items".into(), kind: RelationKind::Table };
    let token = QueryCancellation::default();
    let source = ImportDocument::parse("id\n2\n", ExportFormat::Csv, &token).unwrap();
    let mapping = [SqliteImportMapping { source: "id".into(), target: "id".into() }];
    let inspection = sqlite_import_inspect(&target, &relation, &token).unwrap();
    let review = sqlite_import_preview(&inspection, &source, &mapping, &token).unwrap();

    fs::rename(&target, &moved).unwrap();
    fs::copy(&moved, &target).unwrap();
    assert_eq!(fs::read(&moved).unwrap(), fs::read(&target).unwrap());
    assert!(matches!(sqlite_import_preview(&inspection, &source, &mapping, &token), Err(SqliteImportError::ChangedTarget)));
    assert_eq!(sqlite_import_apply(&target, &review, &token), Err(SqliteImportError::ChangedTarget));
    for file in [&target, &moved] {
        let db = Connection::open(file).unwrap();
        let count: i64 = db.query_row("SELECT count(*) FROM items", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    }
}

#[test]
fn jsonl_import_preserves_embedded_nul_in_sqlite_text() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let db = Connection::open(file.path()).unwrap();
    db.execute_batch("CREATE TABLE items (label TEXT NOT NULL)").unwrap();
    let relation = Relation { name: "items".into(), kind: RelationKind::Table };
    let token = QueryCancellation::default();
    let source = ImportDocument::parse(r#"{"label":"before\u0000after"}"#, ExportFormat::JsonLines, &token).unwrap();
    let mapping = [SqliteImportMapping { source: "label".into(), target: "label".into() }];
    let inspection = sqlite_import_inspect(file.path(), &relation, &token).unwrap();
    let review = sqlite_import_preview(&inspection, &source, &mapping, &token).unwrap();
    assert_eq!(sqlite_import_apply(file.path(), &review, &token), Ok(1));
    let label: String = db.query_row("SELECT label FROM items", [], |row| row.get(0)).unwrap();
    assert_eq!(label, "before\0after");
}
