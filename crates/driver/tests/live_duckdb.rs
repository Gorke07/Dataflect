//! Tests against real DuckDB files: fixtures written here with the bundled DuckDB (the `duckdb` crate the driver
//! links), read by the driver binary as the app runs it. Nothing is downloaded or skipped: the library is part of the
//! build.
//!
//! DuckDB has no Go reference: every reply is checked against what the fixture holds.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{run, run_timed, rust_driver};
use serde_json::{Value, json};

/// Tables with and without a primary key, a large heap for paging, a view, a table whose own column hides `rowid`,
/// every type whose values must stay exact, constraints and indexes, and schemas besides `main`.
const FIXTURE: &str = r#"
CREATE TYPE mood AS ENUM ('sad', 'ok');
CREATE TABLE items (
    id INTEGER PRIMARY KEY, name VARCHAR NOT NULL UNIQUE, price DECIMAL(10, 2) DEFAULT 0 CHECK (price >= 0),
    twice INTEGER GENERATED ALWAYS AS (id * 2) VIRTUAL
);
CREATE INDEX items_price ON items (price, (name || 'x'));
INSERT INTO items VALUES (1, 'bir', 12.50), (2, 'iki', 3.00), (3, '=1+2', 0.10);
CREATE TABLE orders (id INTEGER, item_id INTEGER REFERENCES items (id), PRIMARY KEY (item_id, id));
INSERT INTO orders VALUES (1, 1), (2, 1);
CREATE TABLE kinds (
    h HUGEINT, uh UHUGEINT, d DECIMAL(38, 10), dbl DOUBLE, f REAL, ok BOOLEAN, day DATE, tm TIME, ttz TIMETZ,
    ts TIMESTAMP, tsz TIMESTAMPTZ, tns TIMESTAMP_NS, tms TIMESTAMP_MS, tss TIMESTAMP_S, iv INTERVAL, u UUID, b BLOB,
    bits BIT, m mood, l HUGEINT[], a INTEGER[3], s STRUCT(a INTEGER, "b c" VARCHAR), mp MAP(VARCHAR, HUGEINT),
    un UNION(n INTEGER, t VARCHAR), j JSON, big BIGNUM, note VARCHAR
);
INSERT INTO kinds VALUES (
    -170141183460469231731687303715884105728, 340282366920938463463374607431768211455,
    -1234567890123456789012345678.0123456789, 0.1, 0.1, true, DATE '2024-02-29', TIME '13:00:00.123456',
    TIMETZ '13:00:00+03', TIMESTAMP '2024-02-29 13:00:00.123456', TIMESTAMPTZ '2024-02-29 13:00:00.5+03',
    TIMESTAMP_NS '2024-02-29 13:00:00.123456789', TIMESTAMP_MS '2024-02-29 13:00:00.123', TIMESTAMP_S '2024-02-29 13:00:00',
    INTERVAL '1 year 2 months 3 days 04:05:06.789', '0628ec47-f46f-4904-8646-92142f864841', '\xFF\x00'::BLOB,
    '10110'::BIT, 'ok', [NULL, 170141183460469231731687303715884105727], [1, 2, 3], {'a': 1, 'b c': 'z'},
    MAP {'k': 170141183460469231731687303715884105727}, union_value(t := 'x'), '{"a": {"b": 18446744073709551616}}',
    '123456789012345678901234567890123456789012345678901234567890'::BIGNUM, 'tab	here'
), (
    0, 0, 0, 'nan', 'inf', false, 'infinity', TIME '00:00:00', TIMETZ '00:00:00+00', 'infinity', '-infinity',
    TIMESTAMP_NS '1970-01-01 00:00:00', TIMESTAMP_MS '1970-01-01 00:00:00', TIMESTAMP_S '1970-01-01 00:00:00',
    INTERVAL '0 seconds', '81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9', ''::BLOB, '0'::BIT, 'sad', [], [NULL, NULL, NULL],
    {'a': NULL, 'b c': NULL}, MAP {}, union_value(n := 7), 'null', '-1'::BIGNUM, NULL
);
CREATE TABLE heap (name VARCHAR, qty INTEGER);
INSERT INTO heap SELECT 'n' || lpad(CAST(i + 1 AS VARCHAR), 3, '0'), (i * 7) % 11 FROM range(120) AS r(i);
CREATE TABLE shadow (rowid INTEGER, v VARCHAR);
INSERT INTO shadow VALUES (2, 'b'), (1, 'a');
CREATE VIEW item_names AS SELECT id, name FROM items;
CREATE SCHEMA other;
CREATE TABLE other.items (id INTEGER, label VARCHAR);
INSERT INTO other.items VALUES (10, 'başka');
CREATE SCHEMA "şema";
CREATE TABLE "şema"."Ürün" ("Adı" VARCHAR, fiyat DECIMAL(10, 2));
INSERT INTO "şema"."Ürün" VALUES ('çay', 3.50);
CHECKPOINT;
"#;

/// A directory of fixture files, by their canonical paths (the app sends canonical paths; macOS's temporary directory
/// is reached through a link).
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap() }
    }

    fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap()
    }

    /// A DuckDB file written by the bundled library with these statements, closed before the driver reads it.
    fn database(&self, name: &str, statements: &str) -> PathBuf {
        let path = self.root().join(name);
        let connection = duckdb::Connection::open(&path).unwrap();
        connection.execute_batch(statements).unwrap();
        drop(connection);
        path
    }
}

fn request(path: &Path, operation: &str, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut value = json!({
        "operation": operation,
        "source": {"engine": "duckdb", "path": path.to_str().unwrap(), "read_only": true},
    });
    edit(&mut value);
    serde_json::to_vec(&value).unwrap()
}

/// The driver's reply line to `operation`, after its banner.
fn send(path: &Path, operation: &str, edit: impl FnOnce(&mut Value)) -> String {
    let outcome = run(&rust_driver(), &["--native-protocol=32", operation], &request(path, operation, edit), true);
    let reply = outcome.stdout.strip_prefix("dataflect-database-driver native-protocol=32\n").unwrap_or_else(|| panic!("{operation}: {:?}", outcome.stdout));
    reply.trim_end().to_owned()
}

fn reply(path: &Path, operation: &str, edit: impl FnOnce(&mut Value)) -> Value {
    let reply = send(path, operation, edit);
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{operation}: {reply}"))
}

/// The file and row count of an export, or `None` when it failed.
fn export(path: &Path, operation: &str, edit: impl FnOnce(&mut Value)) -> Option<(String, u32)> {
    let outcome = run(&rust_driver(), &["--native-protocol=32", operation], &request(path, operation, edit), true);
    let mut rest = outcome.raw.strip_prefix(b"dataflect-database-driver native-protocol=32\n".as_slice())?.strip_prefix(b"CYDBEXP1".as_slice())?;
    let mut file = Vec::new();
    loop {
        let length = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        rest = &rest[4..];
        if length == 0 {
            let count = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
            assert_eq!(outcome.code, Some(0));
            return (rest.len() == 4).then(|| (String::from_utf8(file).unwrap(), count));
        }
        file.extend_from_slice(rest.get(..length)?);
        rest = &rest[length..];
    }
}

fn object(schema: &str, name: &str, kind: &str) -> Value {
    json!({"schema": schema, "name": name, "kind": kind})
}

fn issue(reply: &Value) -> &str {
    reply["native_read_issue"]["code"].as_str().unwrap_or_else(|| panic!("no read issue: {reply}"))
}

fn column<'a>(grid: &'a Value, index: usize) -> Vec<&'a str> {
    let rows = grid["rows"].as_array().unwrap_or_else(|| panic!("no rows: {grid}"));
    rows.iter().map(|row| row[index]["text"].as_str().unwrap_or_else(|| panic!("no cell {index}: {grid}"))).collect()
}

fn query(path: &Path, sql: &str) -> Value {
    reply(path, "query", |value| value["sql"] = sql.into())
}

fn grid(reply: &Value) -> &Value {
    reply.get("grid").unwrap_or_else(|| panic!("no grid: {reply}"))
}

/// Every file in the fixture directory with its bytes, to show that reading changed nothing and left nothing beside
/// the file (no `.wal`, no `.tmp` directory).
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let bytes = if entry.file_type().unwrap().is_file() { std::fs::read(entry.path()).unwrap() } else { Vec::new() };
            (entry.file_name().into_string().unwrap(), bytes)
        })
        .collect();
    files.sort();
    files
}

#[test]
fn duckdb_reads_its_catalog_and_rows() {
    let files = Files::new();
    let path = files.database("app.duckdb", FIXTURE);
    let before = snapshot(&files.root());
    assert_eq!(before.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["app.duckdb"]);
    assert_eq!(send(&path, "verify-profile", |_| {}), r#"{"profile_verified":true}"#);
    catalog(&path);
    browsing(&path);
    structures(&path);
    queries(&path);
    exports(&path);
    locked_down(&path);
    refusals(&path);
    assert!(
        snapshot(&files.root()) == before,
        "reading changed the directory: {:?}",
        snapshot(&files.root()).iter().map(|(name, _)| name.clone()).collect::<Vec<_>>()
    );
}

/// Objects, lookups and searches cover every schema of the file's catalog, and nothing of DuckDB's own.
fn catalog(path: &Path) {
    let objects = reply(path, "objects", |_| {});
    assert_eq!(
        objects,
        json!({"objects": [
            object("main", "heap", "table"), object("main", "item_names", "view"), object("main", "items", "table"),
            object("main", "kinds", "table"), object("main", "orders", "table"), object("main", "shadow", "table"),
            object("other", "items", "table"), object("şema", "Ürün", "table"),
        ]})
    );
    let lookup = |schema: &str, name: &str| reply(path, "lookup-object", |value| value["object"] = object(schema, name, ""));
    assert_eq!(lookup("other", "items"), json!({"objects": [object("other", "items", "table")]}));
    assert_eq!(lookup("main", "item_names"), json!({"objects": [object("main", "item_names", "view")]}));
    assert_eq!(lookup("şema", "Ürün"), json!({"objects": [object("şema", "Ürün", "table")]}));
    // Names are exact, and DuckDB's catalog views and temporary objects are no objects of the file.
    for (schema, name) in [("main", "ITEMS"), ("main", "duckdb_tables"), ("information_schema", "tables"), ("pg_catalog", "pg_class"), ("temp", "x")] {
        assert_eq!(lookup(schema, name), json!({}), "{schema}.{name}");
    }
    let search = |query: &str, schema: Value, after: Value| {
        reply(path, "search-objects", |value| value["object_search"] = json!({"query": query, "schema": schema, "after": after}))
    };
    assert_eq!(
        search("ITEM", Value::Null, Value::Null),
        json!({"objects": [
            object("main", "item_names", "view"), object("main", "items", "table"), object("other", "items", "table"),
        ]})
    );
    assert_eq!(search("item", Value::Null, object("main", "items", "table")), json!({"objects": [object("other", "items", "table")]}));
    assert_eq!(search("view", Value::Null, Value::Null), json!({"objects": [object("main", "item_names", "view")]}));
    assert_eq!(search("", "şema".into(), Value::Null), json!({"objects": [object("şema", "Ürün", "table")]}));
    assert_eq!(search("ürün", Value::Null, Value::Null)["objects"].as_array().unwrap().len(), 1, "lower() folds non-ASCII letters");
}

/// The grid shows every type exactly, pages are deterministic, and filters and the search match the shown text.
fn browsing(path: &Path) {
    let open = |object: Value, browse: Value| {
        reply(path, "open-object", |value| {
            value["object"] = object;
            if !browse.is_null() {
                value["browse"] = browse;
            }
        })
    };
    let kinds = open(object("main", "kinds", "table"), Value::Null);
    let kinds = grid(&kinds);
    assert_eq!(kinds["columns"].as_array().unwrap().len(), 27, "the row id is never shown: {kinds}");
    let first: Vec<&str> = kinds["rows"][0].as_array().unwrap().iter().map(|cell| cell["text"].as_str().unwrap()).collect();
    assert_eq!(
        first,
        [
            "-170141183460469231731687303715884105728",
            "340282366920938463463374607431768211455",
            "-1234567890123456789012345678.0123456789",
            "0.1",
            "0.1",
            "true",
            "2024-02-29",
            "13:00:00.123456",
            "13:00:00+03",
            "2024-02-29T13:00:00.123456Z",
            "2024-02-29T10:00:00.5Z",
            "2024-02-29T13:00:00.123456789Z",
            "2024-02-29T13:00:00.123Z",
            "2024-02-29T13:00:00Z",
            "1 year 2 months 3 days 04:05:06.789",
            "0628ec47-f46f-4904-8646-92142f864841",
            "ff00",
            "10110",
            "ok",
            "[NULL, 170141183460469231731687303715884105727]",
            "[1, 2, 3]",
            "{'a': 1, 'b c': z}",
            "{k=170141183460469231731687303715884105727}",
            "x",
            r#"{"a": {"b": 18446744073709551616}}"#,
            "123456789012345678901234567890123456789012345678901234567890",
            "tab\there",
        ]
    );
    assert_eq!(kinds["rows"][0][16]["kind"], "blob");
    let second: Vec<&str> = kinds["rows"][1].as_array().unwrap().iter().map(|cell| cell["text"].as_str().unwrap()).collect();
    assert_eq!(&second[2..5], ["0.0000000000", "nan", "inf"]);
    assert_eq!(&second[9..11], ["infinity", "-infinity"], "infinities keep DuckDB's text");
    assert_eq!(kinds["rows"][1][26], json!({"kind": "null", "text": ""}));

    // 120 rows without a key: pages of 50 in row-id order, then by the user's sort with the row id as tiebreaker.
    let heap = object("main", "heap", "table");
    let mut names = Vec::new();
    for page in 0..3 {
        let reply = open(heap.clone(), json!({"page": page}));
        let grid = grid(&reply);
        assert_eq!(grid["more_rows"], page < 2, "page {page}");
        names.extend(column(grid, 0).into_iter().map(str::to_owned));
    }
    assert_eq!(names, (1..=120).map(|i| format!("n{i:03}")).collect::<Vec<_>>());
    let mut sorted = Vec::new();
    for page in 0..3 {
        let reply = open(heap.clone(), json!({"page": page, "sorts": [{"column": "qty", "descending": true}]}));
        sorted.extend(
            grid(&reply)["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (row[1]["text"].as_str().unwrap().parse::<i64>().unwrap(), row[0]["text"].as_str().unwrap().to_owned())),
        );
    }
    let mut expected: Vec<(i64, String)> = (0..120).map(|i: i64| ((i * 7) % 11, format!("n{:03}", i + 1))).collect();
    expected.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    assert_eq!(sorted, expected, "ties keep the row-id order across pages");
    let filtered = open(heap.clone(), json!({"filters": [{"column": "name", "value": "N11"}], "sorts": [{"column": "name", "descending": false}]}));
    assert_eq!(column(grid(&filtered), 0), ["n110", "n111", "n112", "n113", "n114", "n115", "n116", "n117", "n118", "n119"]);
    // Filters and the search match what the grid shows: ISO timestamps, hex bytes, nested text.
    for (browse, rows) in [
        (json!({"filters": [{"column": "ts", "value": "2024-02-29T13"}]}), 1),
        (json!({"filters": [{"column": "tsz", "value": "T10:00:00.5Z"}]}), 1),
        (json!({"filters": [{"column": "b", "value": "FF0"}]}), 1),
        (json!({"filters": [{"column": "mp", "value": "k=1701"}]}), 1),
        (json!({"filters": [{"column": "note", "value": "\t"}]}), 1),
        (json!({"search": "81B4A7D2"}), 1),
        (json!({"search": "nothing-like-it"}), 0),
    ] {
        let reply = open(object("main", "kinds", "table"), browse.clone());
        assert_eq!(grid(&reply)["rows"].as_array().unwrap().len(), rows, "{browse}");
    }
    let refused = open(object("main", "kinds", "table"), json!({"sorts": [{"column": "l", "descending": false}]}));
    assert_eq!(issue(&refused), "failed", "nested values have no order");
    // A column named rowid hides DuckDB's row id; the table is ordered by its columns, and its own rowid is shown.
    let shadow = open(object("main", "shadow", "table"), Value::Null);
    assert_eq!(grid(&shadow)["columns"], json!(["rowid", "v"]));
    assert_eq!(column(grid(&shadow), 0), ["1", "2"]);
    let view = open(object("main", "item_names", "view"), json!({"sorts": [{"column": "name", "descending": true}]}));
    assert_eq!(column(grid(&view), 1), ["iki", "bir", "=1+2"]);
    let other = open(object("şema", "Ürün", "table"), Value::Null);
    assert_eq!(grid(&other)["columns"], json!(["Adı", "fiyat"]));
    assert_eq!(column(grid(&other), 1), ["3.50"]);
    // An object must be listed with its kind.
    assert_eq!(issue(&open(object("main", "items", "view"), Value::Null)), "failed");
    assert_eq!(issue(&open(object("main", "missing", "table"), Value::Null)), "failed");
}

fn structures(path: &Path) {
    let structure =
        |schema: &str, name: &str, kind: &str| reply(path, "relation-structure", |value| value["object"] = object(schema, name, kind))["structure"].clone();
    let items = structure("main", "items", "table");
    let columns: Vec<(&str, &str, bool, i64, bool)> = items["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| {
            (
                column["name"].as_str().unwrap(),
                column["data_type"].as_str().unwrap(),
                column["nullable"].as_bool().unwrap(),
                column["primary_key"].as_i64().unwrap(),
                column["generated"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        columns,
        [
            ("id", "INTEGER", false, 1, false),
            ("name", "VARCHAR", false, 0, false),
            ("price", "DECIMAL(10,2)", true, 0, false),
            ("twice", "INTEGER", true, 0, true)
        ]
    );
    assert_eq!(items["columns"][2]["default"]["text"], "0");
    assert_eq!(items["columns"][3]["default"]["text"], "CAST((id * 2) AS INTEGER)");
    let constraints: Vec<(&str, &str)> =
        items["constraints"].as_array().unwrap().iter().map(|c| (c["kind"].as_str().unwrap(), c["definition"]["text"].as_str().unwrap())).collect();
    assert_eq!(
        constraints,
        [
            ("Not null", "NOT NULL"),
            ("Primary key", "PRIMARY KEY(id)"),
            ("Unique", "UNIQUE(\"name\")"),
            ("Not null", "NOT NULL"),
            ("Check", "CHECK((price >= 0))")
        ]
    );
    let indexes: Vec<(&str, &str, i64, &str)> = items["indexes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["name"].as_str().unwrap(), i["kind"].as_str().unwrap(), i["position"].as_i64().unwrap(), i["key_part"]["text"].as_str().unwrap()))
        .collect();
    assert_eq!(indexes, [("items_price", "Index", 1, "price"), ("items_price", "Index", 2, "((\"name\" || 'x'))")]);
    let orders = structure("main", "orders", "table");
    let keys: Vec<i64> = orders["columns"].as_array().unwrap().iter().map(|column| column["primary_key"].as_i64().unwrap()).collect();
    assert_eq!(keys, [2, 1], "positions follow the key, not the columns");
    assert!(
        orders["constraints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["kind"] == "Foreign key" && c["definition"]["text"].as_str().unwrap().contains("REFERENCES items(id)")),
        "{orders}"
    );
    let view = structure("main", "item_names", "view");
    assert_eq!(view["definition"]["text"], "CREATE VIEW item_names AS SELECT id, \"name\" FROM items;");
    assert_eq!(view["constraints"], json!([]));
    let kinds = structure("main", "kinds", "table");
    let types: Vec<&str> = kinds["columns"].as_array().unwrap().iter().map(|column| column["data_type"].as_str().unwrap()).collect();
    assert_eq!(types[..3], ["HUGEINT", "UHUGEINT", "DECIMAL(38,10)"]);
    assert!(types.contains(&"STRUCT(a INTEGER, \"b c\" VARCHAR)") && types.contains(&"MAP(VARCHAR, HUGEINT)") && types.contains(&"BIGNUM"), "{types:?}");
    let catalog = reply(path, "sql-catalog", |value| value["object"] = object("other", "items", "table"))["sql_catalog"].clone();
    assert_eq!(catalog["tables"][0], json!({"schema": "other", "name": "items", "columns": ["id", "label"]}), "the selected relation comes first");
    assert_eq!(catalog["tables"].as_array().unwrap().len(), 8);
    assert!(catalog["tables"].as_array().unwrap().iter().all(|table| (table["schema"] == "main") == (table["unqualified_visible"] == true)));
}

fn queries(path: &Path) {
    // Values come back exactly, under the statement's own names, also from nested and computed expressions.
    let exact = query(
        path,
        "SELECT 170141183460469231731687303715884105727::UHUGEINT * 2::UHUGEINT AS wide, 0.1::DOUBLE + 0.2 AS sum, [1.5::DECIMAL(38, 37)] AS l, TIMESTAMPTZ '2024-01-01 00:00:00.123456+05:30' AS tz, NULL AS nothing;",
    );
    assert_eq!(grid(&exact)["columns"], json!(["wide", "sum", "l", "tz", "nothing"]));
    let values: Vec<&Value> = grid(&exact)["rows"][0].as_array().unwrap().iter().collect();
    assert_eq!(values[0]["text"], "340282366920938463463374607431768211454");
    assert_eq!(values[1]["text"], "0.30000000000000004");
    assert_eq!(values[2]["text"], "[1.5000000000000000000000000000000000000]");
    assert_eq!(values[3]["text"], "2023-12-31T18:30:00.123456Z");
    assert_eq!(values[4]["kind"], "null");
    // Duplicate names get DuckDB's suffixes, VALUES its column names, SHOW and TABLE their rows.
    assert_eq!(grid(&query(path, "SELECT 1 AS x, 2 AS x, 3 AS X"))["columns"], json!(["x", "x_1", "X_2"]));
    assert_eq!(grid(&query(path, "VALUES (1, 'a')"))["columns"], json!(["col0", "col1"]));
    assert_eq!(column(grid(&query(path, "TABLE other.items")), 1), ["başka"]);
    assert!(column(grid(&query(path, "SHOW TABLES")), 0).contains(&"items"));
    assert_eq!(column(grid(&query(path, "WITH n AS (SELECT name FROM items ORDER BY id DESC) SELECT * FROM n -- last")), 0), ["=1+2", "iki", "bir"]);
    // At most 200 rows.
    let many = query(path, "SELECT * FROM heap");
    assert_eq!((grid(&many)["rows"].as_array().unwrap().len(), &grid(&many)["more_rows"]), (120, &json!(false)));
    let more = query(path, "SELECT range FROM range(1000)");
    assert_eq!((grid(&more)["rows"].as_array().unwrap().len(), &grid(&more)["more_rows"]), (200, &json!(true)));
    // Parameters are bound by DuckDB, never written into the statement.
    let needed = query(path, "SELECT * FROM items WHERE name = {{name}} OR id = {{id}}");
    assert_eq!(needed["required_parameters"], json!(["name", "id"]));
    let bound = reply(path, "query", |value| {
        value["sql"] = "SELECT id FROM items WHERE name = {{name}} OR id = {{id}} ORDER BY id".into();
        value["parameters"] = json!({"name": {"kind": "text", "text": "x' OR '1'='1"}, "id": {"kind": "integer", "text": "2"}});
    });
    assert_eq!(column(grid(&bound), 0), ["2"]);
    let typed = reply(path, "query", |value| {
        value["sql"] = "SELECT {{v}} AS v".into();
        value["parameters"] = json!({"v": {"kind": "text", "text": "metin"}});
    });
    assert_eq!(column(grid(&typed), 0), ["metin"]);
    // EXPLAIN is DuckDB's text plan, a line a row.
    let plan = reply(path, "explain", |value| value["sql"] = "SELECT * FROM items WHERE id = 1".into());
    assert_eq!(grid(&plan)["columns"], json!(["explain"]));
    assert!(column(grid(&plan), 0).iter().any(|line| line.contains("Table: app.main.items")), "{plan}");
    // Errors keep their kind and never their text.
    assert_eq!(send(path, "query", |value| value["sql"] = "SELECT * FROM missing".into()), r#"{"native_read_issue":{"code":"failed"}}"#);
    assert_eq!(issue(&query(path, "SELECT FROM WHERE (")), "syntax_error");
}

fn exports(path: &Path) {
    let table = export(path, "native-export-csv", |value| value["object"] = object("main", "items", "table")).unwrap();
    assert_eq!(table, ("id,name,price,twice\n1,bir,12.50,2\n2,iki,3.00,4\n3,'=1+2,0.10,6\n".to_owned(), 3));
    let sorted = export(path, "native-export-csv", |value| {
        value["object"] = object("main", "heap", "table");
        value["browse"] = json!({"filters": [{"column": "name", "value": "n00"}], "sorts": [{"column": "name", "descending": true}]});
    })
    .unwrap();
    assert_eq!(sorted.1, 9);
    assert!(sorted.0.starts_with("name,qty\nn009,1\nn008,5\n"), "{}", sorted.0);
    let lines =
        export(path, "native-export-jsonl", |value| value["sql"] = "SELECT h, uh, d, dbl, ok, tsz, b, l, s, mp, j, big, note FROM kinds WHERE ok".into())
            .unwrap();
    assert_eq!(lines.1, 1);
    let row: Value = serde_json::from_str(lines.0.trim_end()).unwrap();
    assert_eq!(lines.0.matches("-170141183460469231731687303715884105728,").count(), 1, "numbers keep every digit: {}", lines.0);
    assert!(lines.0.contains(r#""d":-1234567890123456789012345678.0123456789,"#), "{}", lines.0);
    assert_eq!(row["ok"], true);
    assert_eq!(row["tsz"], "2024-02-29T10:00:00.5Z");
    assert_eq!(row["b"], json!({"$binary": "/wA="}));
    assert_eq!(row["mp"], "{k=170141183460469231731687303715884105727}");
    assert_eq!(row["j"], r#"{"a": {"b": 18446744073709551616}}"#);
    assert_eq!(row["note"], "tab\there");
    let parameters = export(path, "native-export-csv", |value| {
        value["sql"] = "SELECT name FROM items WHERE id > {{id}} ORDER BY id".into();
        value["parameters"] = json!({"id": {"kind": "integer", "text": "1"}});
    });
    assert_eq!(parameters, Some(("name\niki\n'=1+2\n".to_owned(), 2)));
    // NaN has no number form and bytes no CSV form: the export fails instead of writing something else.
    assert_eq!(export(path, "native-export-jsonl", |value| value["sql"] = "SELECT dbl FROM kinds".into()), None);
    assert_eq!(export(path, "native-export-csv", |value| value["sql"] = "SELECT b FROM kinds".into()), None);
    assert_eq!(export(path, "native-export-csv", |value| value["sql"] = "COPY items TO 'x.csv'".into()), None);
}

/// The configuration the driver opens every file with, as DuckDB reports it, cannot be changed by a query.
fn locked_down(path: &Path) {
    let settings = query(
        path,
        "SELECT name, value FROM duckdb_settings() WHERE name IN ('access_mode', 'enable_external_access', 'autoinstall_known_extensions', 'autoload_known_extensions', 'allow_community_extensions', 'allow_unsigned_extensions', 'lock_configuration', 'temp_directory') ORDER BY name",
    );
    let pairs: Vec<(&str, &str)> = column(grid(&settings), 0).into_iter().zip(column(grid(&settings), 1)).collect();
    assert_eq!(
        pairs,
        [
            ("access_mode", "read_only"),
            ("allow_community_extensions", "false"),
            ("allow_unsigned_extensions", "false"),
            ("autoinstall_known_extensions", "false"),
            ("autoload_known_extensions", "false"),
            ("enable_external_access", "false"),
            ("lock_configuration", "true"),
            ("temp_directory", ""),
        ]
    );
    // Reads the driver's check passes, refused by DuckDB because of that configuration: other files, URLs, globs.
    let outside = std::env::temp_dir().join("dataflect-duckdb-outside.csv");
    std::fs::write(&outside, "a\n1\n").unwrap();
    let outside = outside.to_str().unwrap().to_owned();
    for sql in [
        format!("SELECT * FROM read_csv('{outside}')"),
        // A file name as a table name reads the file through DuckDB's replacement scan.
        format!("SELECT * FROM '{outside}'"),
        format!("SELECT * FROM read_text('{outside}')"),
        format!("SELECT * FROM read_blob('{outside}')"),
        "SELECT * FROM read_text('/etc/passwd')".to_owned(),
        "SELECT * FROM glob('/*')".to_owned(),
        "SELECT * FROM read_json('https://example.com/x.json')".to_owned(),
        "SELECT * FROM read_csv('https://example.com/x.csv')".to_owned(),
        "SELECT * FROM duckdb_secrets()".to_owned(),
    ] {
        assert_eq!(issue(&query(path, &sql)), "permission_denied", "{sql}");
    }
    // The parquet and httpfs extensions are neither built in nor loadable.
    for sql in ["SELECT * FROM 'https://example.com/x.parquet'", "SELECT * FROM read_parquet('https://example.com/x.parquet')"] {
        assert_eq!(issue(&query(path, sql)), "failed", "{sql}");
    }
    assert_eq!(column(grid(&query(path, "SELECT current_setting('enable_external_access')")), 0), ["false"]);
    let _ = std::fs::remove_file(&outside);
}

/// Every statement that is not a single read is refused before it reaches DuckDB, and every operation but the reads.
fn refusals(path: &Path) {
    for sql in [
        "INSERT INTO items VALUES (9, 'x', 1)",
        "UPDATE items SET name = 'x'",
        "DELETE FROM items",
        "CREATE TABLE made (a INTEGER)",
        "CREATE TEMP TABLE made (a INTEGER)",
        "DROP TABLE items",
        "COPY items TO 'out.csv'",
        "COPY (SELECT 1) TO '/tmp/out.csv'",
        "EXPORT DATABASE 'out'",
        "INSTALL httpfs",
        "LOAD httpfs",
        "ATTACH 'other.duckdb' AS other_db",
        "ATTACH ':memory:' AS m",
        "DETACH app",
        "SET enable_external_access = true",
        "RESET lock_configuration",
        "PRAGMA enable_profiling",
        "CALL pragma_version()",
        "CHECKPOINT",
        "VACUUM",
        "CREATE SECRET s (TYPE s3, KEY_ID 'k', SECRET 's')",
        "USE other",
        "SELECT 1; COPY items TO 'out.csv'",
        "SELECT 1 INTO made",
        "DESCRIBE items",
    ] {
        assert_eq!(issue(&query(path, sql)), "failed", "{sql}");
    }
    // A parenthesis that would close the driver's own subquery is a syntax error before DuckDB sees it.
    assert_eq!(issue(&query(path, "SELECT 1) UNION ALL (SELECT 2")), "syntax_error");
    let table = object("main", "items", "table");
    for (operation, extra) in [
        ("object-relationships", json!({"object": table})),
        ("native-schema-names", json!({})),
        ("native-schema-snapshot", json!({"schema_name": "main"})),
        ("native-data-snapshot", json!({"object": table})),
        ("native-data-scan", json!({"object": table, "native_data_scan": {"limit": 10}})),
        ("diagnose-query", json!({"sql": "SELECT 1"})),
        ("native-query-script", json!({"sql": "SELECT 1", "sql_script": [{"start": 0, "end": 8}]})),
        ("session-activity", json!({})),
        ("connection-diagnostics", json!({})),
        ("query", json!({"sql": "SELECT 1; SELECT 2", "sql_cursor": 0})),
    ] {
        let reply = send(path, operation, |value| value.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone()));
        assert!(
            matches!(
                reply.as_str(),
                r#"{"error":"Invalid database request."}"#
                    | r#"{"native_data_issue":{"code":"invalid_request"}}"#
                    | r#"{"query_script_issue":{"code":"invalid_request"}}"#
            ),
            "{operation}: {reply}"
        );
    }
    let writable = send(path, "verify-profile", |value| value["source"]["read_only"] = false.into());
    assert_eq!(writable, r#"{"error":"Invalid database request."}"#);
    let with_host = send(path, "objects", |value| value["source"]["host"] = "db".into());
    assert_eq!(with_host, r#"{"error":"Invalid database request."}"#);
}

/// Files the driver must not read, and why: each refused before DuckDB opens it, or by DuckDB with an honest issue.
#[test]
fn duckdb_refuses_files_it_cannot_read() {
    let files = Files::new();
    let root = files.root();
    let path = files.database("app.duckdb", "CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1);");
    let verify = |path: &Path| send(path, "verify-profile", |_| {});
    let issue_of = |path: &Path| {
        let reply = verify(path);
        let value: Value = serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{}: {reply:?}", path.display()));
        value["native_read_issue"]["code"].as_str().unwrap_or_else(|| panic!("{}: {reply}", path.display())).to_owned()
    };
    assert_eq!(verify(&path), r#"{"profile_verified":true}"#);
    // Paths: missing, relative, not canonical, a directory, a symbolic link (the app's SQLite workspace refuses links too).
    assert_eq!(issue_of(&root.join("missing.duckdb")), "file_unavailable");
    assert_eq!(issue_of(Path::new("app.duckdb")), "file_unavailable");
    assert_eq!(issue_of(&root.join(".").join("app.duckdb")), "file_unavailable");
    assert_eq!(issue_of(&root.join("sub/../app.duckdb")), "file_unavailable");
    std::fs::create_dir(root.join("sub")).unwrap();
    assert_eq!(issue_of(&root.join("sub")), "file_unavailable");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&path, root.join("link.duckdb")).unwrap();
        assert_eq!(issue_of(&root.join("link.duckdb")), "file_unavailable");
        std::os::unix::fs::symlink(&root, root.join("dirlink")).unwrap();
        assert_eq!(issue_of(&root.join("dirlink/app.duckdb")), "file_unavailable", "a link in a parent directory is refused too");
        let fifo = root.join("fifo.duckdb");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path in our temporary directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(issue_of(&fifo), "file_unavailable", "a FIFO is never opened, so the driver cannot block on it");
        use std::os::unix::fs::PermissionsExt;
        let unreadable = files.database("unreadable.duckdb", "CREATE TABLE t (a INTEGER);");
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads any file; everyone else is refused.
        if std::fs::read(&unreadable).is_err() {
            assert_eq!(issue_of(&unreadable), "permission_denied");
        }
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // Contents: not DuckDB, too short, damaged, written by a storage version the bundled DuckDB cannot read, encrypted.
    let sqlite = root.join("app.sqlite");
    let mut sqlite_bytes = b"SQLite format 3\0".to_vec();
    sqlite_bytes.resize(16384, 0);
    std::fs::write(&sqlite, sqlite_bytes).unwrap();
    assert_eq!(issue_of(&sqlite), "not_duckdb");
    std::fs::write(root.join("text.duckdb"), "hello").unwrap();
    assert_eq!(issue_of(&root.join("text.duckdb")), "not_duckdb");
    std::fs::write(root.join("zeros.duckdb"), vec![0u8; 65536]).unwrap();
    assert_eq!(issue_of(&root.join("zeros.duckdb")), "not_duckdb");
    let original = std::fs::read(&path).unwrap();
    let altered = |name: &str, edit: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = original.clone();
        edit(&mut bytes);
        let target = root.join(name);
        std::fs::write(&target, bytes).unwrap();
        target
    };
    let damaged = altered("damaged.duckdb", &|bytes| bytes[40] ^= 0xff);
    assert_eq!(issue_of(&damaged), "not_duckdb", "a header that fails DuckDB's checksum");
    let truncated = altered("truncated.duckdb", &|bytes| bytes.truncate(4096 * 3));
    assert!(matches!(issue_of(&truncated).as_str(), "not_duckdb" | "failed"), "{}", issue_of(&truncated));
    for version in [39u64, 63, 70, 1000] {
        let old = altered("version.duckdb", &|bytes| bytes[12..20].copy_from_slice(&version.to_le_bytes()));
        assert_eq!(issue_of(&old), "unsupported_duckdb_storage", "storage version {version}");
    }
    let encrypted = altered("encrypted.duckdb", &|bytes| bytes[20] |= 1);
    assert_eq!(issue_of(&encrypted), "unsupported_duckdb_storage");
    // A writer in another process holds DuckDB's exclusive lock: a read-only open cannot take its shared one.
    let writer = duckdb::Connection::open(&path).unwrap();
    assert_eq!(issue_of(&path), "duckdb_file_locked");
    drop(writer);
    assert_eq!(verify(&path), r#"{"profile_verified":true}"#);
    // Concurrent readers share the file.
    let reader = duckdb::Connection::open_with_flags(&path, duckdb::Config::default().access_mode(duckdb::AccessMode::ReadOnly).unwrap()).unwrap();
    assert_eq!(verify(&path), r#"{"profile_verified":true}"#);
    drop(reader);
}

/// A long statement ends at the operation's budget, or at once when the app cancels, interrupted inside DuckDB.
#[test]
fn duckdb_interrupts_long_statements() {
    let files = Files::new();
    let path = files.database("app.duckdb", "CREATE TABLE t (a INTEGER);");
    let slow = "SELECT count(*) FROM range(100000000000) AS a(x) WHERE hash(x) = 0";
    let cancelled = request(&path, "query", |value| value["sql"] = slow.into());
    let (outcome, took) = run_timed(&rust_driver(), &["--native-protocol=32", "query"], &cancelled, true, Some(Duration::from_millis(1500)), &[]);
    assert!(outcome.stdout.ends_with("{\"native_read_issue\":{\"code\":\"cancelled\"}}\n"), "{:?}", outcome.stdout);
    assert!(took < Duration::from_secs(4), "{took:?}");
    // An export reads on DuckDB's thread while the frames are written: cancelling it stops the read as promptly.
    let request_export = request(&path, "native-export-csv", |value| value["sql"] = slow.into());
    let (outcome, took) =
        run_timed(&rust_driver(), &["--native-protocol=32", "native-export-csv"], &request_export, true, Some(Duration::from_millis(1500)), &[]);
    assert_ne!(outcome.code, Some(0), "{:?}", outcome.stdout);
    assert!(took < Duration::from_secs(4), "{took:?}");
    let started = Instant::now();
    let reply = query(&path, slow);
    assert_eq!(issue(&reply), "timeout", "{reply}");
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(12) && took < Duration::from_secs(16), "{took:?}");
    // The interrupted reads left the file as it was and readable.
    assert_eq!(send(&path, "verify-profile", |_| {}), r#"{"profile_verified":true}"#);
}
