//! The fixed native protocol surface for DuckDB: reads only.
//!
//! A DuckDB connection is a local database file the companion opens read-only, so DuckDB itself refuses every write.
//! The companion admits exactly the operations below for it, over a source that is the file's absolute, canonical
//! path and the read-only flag: there is no server, account, password, TLS, SSH route or client certificate. Every
//! other request for DuckDB, including every write, is refused here before the companion starts, so no path the
//! companion would refuse is ever half-offered. The companion does not read DuckDB's foreign keys: relationships are
//! not among the operations, and the interface does not offer the diagram or following a key
//! (`Engine::has_relationships`).

use super::*;

/// The operations the companion answers for DuckDB.
pub(super) const OPERATIONS: [&str; 11] = [
    "verify-profile",
    "objects",
    "lookup-object",
    "search-objects",
    "open-object",
    "query",
    "explain",
    "relation-structure",
    "sql-catalog",
    "native-export-csv",
    "native-export-jsonl",
];

/// The longest search text the companion accepts.
const SEARCH_BYTES: usize = 1024;
/// The longest filter value or grid search, in bytes.
const TERM_BYTES: usize = 256;

impl BrowseRequest {
    /// The settings the companion accepts for a DuckDB relation: page numbers only, and at most five filters and sorts
    /// on distinct, named columns.
    fn valid_duckdb(&self) -> bool {
        self.page <= 1_000_000
            && self.after().is_none()
            && self.search.as_ref().is_none_or(|term| !term.is_empty() && term.len() <= TERM_BYTES && !term.contains('\0'))
            && self.filters.len() <= 5
            && self.sorts.len() <= 5
            && self
                .filters
                .iter()
                .all(|filter| valid_identifier(&filter.column) && !filter.value.is_empty() && filter.value.len() <= TERM_BYTES && !filter.value.contains('\0'))
            && self
                .sorts
                .iter()
                .enumerate()
                .all(|(index, sort)| valid_identifier(&sort.column) && !self.sorts[..index].iter().any(|previous| previous.column == sort.column))
    }
}

impl Request<'_> {
    /// Admit a DuckDB request only when it is one of [`OPERATIONS`] in the shape the companion answers.
    pub(super) fn validate_duckdb_wire(&self) -> Result<(), ProbeError> {
        let source = &self.source;
        // A read-only file and nothing else. The serializer writes only the engine, path and read-only flag for DuckDB,
        // so every server field must be empty here: a value set on one would otherwise vanish silently on the wire.
        if source.engine != "duckdb"
            || !source.read_only
            || !source.path.is_some_and(super::super::endpoint::valid_duckdb_path)
            || !source.host.is_empty()
            || source.port != 0
            || source.database != super::super::endpoint::DUCKDB_DEFAULT_SCHEMA
            || !source.user.is_empty()
            || !source.password.is_empty()
            || source.ca_certificate_pem.is_some()
            || source.client_certificate_pem.is_some()
            || source.client_private_key_pem.is_some()
            || source.client_identity_required
            || source.ssh_bastion.is_some()
            || !source.ssh_jumps.is_empty()
            || !source.ssh_auth.is_empty()
            || source.ssh_master.is_some()
            || source.mysql_session_time_zone.is_some()
        {
            return Err(ProbeError::Rejected);
        }
        // No write, script, comparison, import, transfer, migration or edit input, and no editor cursor: the app runs
        // the statement it resolved itself.
        if !OPERATIONS.contains(&self.operation)
            || self.sql_cursor.is_some()
            || self.sql_span.is_some()
            || self.sql_script.is_some()
            || self.changes.is_some()
            || self.reviewed_change_digest.is_some()
            || self.native_review.is_some()
            || self.write_environment.is_some()
            || self.schema_name.is_some()
            || self.native_import.is_some()
            || self.native_data_transfer.is_some()
            || self.native_data_scan.is_some()
            || self.native_data_probe.is_some()
            || self.native_sql_write.is_some()
            || self.native_migration.is_some()
            || self.native_sqlserver_edit.is_some()
            || self.object_search.is_some() != (self.operation == "search-objects")
        {
            return Err(ProbeError::Rejected);
        }
        let export = matches!(self.operation, "native-export-csv" | "native-export-jsonl");
        let accepts_sql = matches!(self.operation, "query" | "explain") || export;
        let sql = self.sql.is_some_and(|sql| sql.len() <= MAX_SQL_BYTES && !sql.trim().is_empty() && !sql.contains('\0'));
        if (!accepts_sql && self.sql.is_some()) || self.parameters.as_ref().is_some_and(|values| !accepts_sql || self.sql.is_none() || values.is_empty()) {
            return Err(ProbeError::Rejected);
        }
        let relation = |relation| valid_relation(Engine::DuckDb, relation);
        let allowed = match self.operation {
            "verify-profile" | "objects" => self.object.is_none() && self.browse.is_none(),
            "search-objects" => {
                self.object.is_none()
                    && self.browse.is_none()
                    && self.object_search.as_ref().is_some_and(|search| search.query.len() <= SEARCH_BYTES && !search.query.contains('\0'))
            }
            "lookup-object" => {
                self.object.is_some_and(|key| key.kind.is_empty() && valid_identifier(&key.schema) && valid_identifier(&key.name)) && self.browse.is_none()
            }
            "sql-catalog" => self.object.is_none_or(relation) && self.browse.is_none(),
            "open-object" => self.object.is_some_and(relation) && self.browse.is_none_or(BrowseRequest::valid_duckdb),
            "relation-structure" => self.object.is_some_and(relation) && self.browse.is_none(),
            "query" | "explain" => self.object.is_none() && self.browse.is_none() && sql,
            _ if self.sql.is_some() => self.object.is_none() && self.browse.is_none() && sql,
            // An export of a relation starts at its first row, with the grid's filters, sorts and search.
            _ => self.object.is_some_and(relation) && self.browse.is_none_or(|browse| browse.page == 0 && browse.valid_duckdb()),
        };
        if allowed { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// Replies of the real companion for DuckDB, captured from the fixture of `crates/driver/tests/live_duckdb.rs` and kept
/// unedited, so the app's checks are tested against what it really receives rather than against the shape the app
/// expects. `OPEN_KINDS` opens the table holding one column of each DuckDB type the companion renders; `QUERY` answers
/// `SELECT id, name FROM items ORDER BY id` and `EXPLAIN` is the plan of a scan of `items` filtered on `id = 1`.
#[cfg(test)]
pub(in super::super::super) mod captured {
    pub(in super::super::super) const OBJECTS: &str = r#"{"objects":[{"schema":"main","name":"heap","kind":"table"},{"schema":"main","name":"item_names","kind":"view"},{"schema":"main","name":"items","kind":"table"},{"schema":"main","name":"kinds","kind":"table"},{"schema":"main","name":"orders","kind":"table"},{"schema":"main","name":"shadow","kind":"table"},{"schema":"other","name":"items","kind":"table"},{"schema":"şema","name":"Ürün","kind":"table"}]}"#;
    pub(in super::super::super) const LOOKUP_MISSING: &str = r#"{}"#;
    pub(in super::super::super) const STRUCTURE_VIEW: &str = r#"{"structure":{"relation":{"schema":"main","name":"item_names","kind":"view"},"columns":[{"name":"id","data_type":"INTEGER","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"name","data_type":"VARCHAR","nullable":true,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"definition":{"text":"CREATE VIEW item_names AS SELECT id, \"name\" FROM items;","truncated":false},"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    pub(in super::super::super) const STRUCTURE_ITEMS: &str = r#"{"structure":{"relation":{"schema":"main","name":"items","kind":"table"},"columns":[{"name":"id","data_type":"INTEGER","nullable":false,"primary_key":1,"identity":false,"generated":false},{"name":"name","data_type":"VARCHAR","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"price","data_type":"DECIMAL(10,2)","nullable":true,"default":{"text":"0","truncated":false},"primary_key":0,"identity":false,"generated":false},{"name":"twice","data_type":"INTEGER","nullable":true,"default":{"text":"CAST((id * 2) AS INTEGER)","truncated":false},"primary_key":0,"identity":false,"generated":true}],"constraints":[{"name":"items_id_not_null","kind":"Not null","definition":{"text":"NOT NULL","truncated":false}},{"name":"items_id_pkey","kind":"Primary key","definition":{"text":"PRIMARY KEY(id)","truncated":false}},{"name":"items_name_key","kind":"Unique","definition":{"text":"UNIQUE(\"name\")","truncated":false}},{"name":"items_name_not_null","kind":"Not null","definition":{"text":"NOT NULL","truncated":false}},{"name":"items_price_check","kind":"Check","definition":{"text":"CHECK((price \u003e= 0))","truncated":false}}],"indexes":[{"name":"items_price","kind":"Index","method":"ART","position":1,"key_part":{"text":"price","truncated":false},"details":""},{"name":"items_price","kind":"Index","method":"ART","position":2,"key_part":{"text":"((\"name\" || 'x'))","truncated":false},"details":""}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    pub(in super::super::super) const SQL_CATALOG: &str = r#"{"sql_catalog":{"tables":[{"schema":"main","name":"items","columns":["id","name","price","twice"],"unqualified_visible":true},{"schema":"main","name":"heap","columns":["name","qty"],"unqualified_visible":true},{"schema":"main","name":"item_names","columns":["id","name"],"unqualified_visible":true},{"schema":"main","name":"kinds","columns":["h","uh","d","dbl","f","ok","day","tm","ttz","ts","tsz","tns","tms","tss","iv","u","b","bits","m","l","a","s","mp","un","j","big","note"],"unqualified_visible":true},{"schema":"main","name":"orders","columns":["id","item_id"],"unqualified_visible":true},{"schema":"main","name":"shadow","columns":["rowid","v"],"unqualified_visible":true},{"schema":"other","name":"items","columns":["id","label"]},{"schema":"şema","name":"Ürün","columns":["Adı","fiyat"]}],"truncated":false}}"#;
    pub(in super::super::super) const SEARCH: &str = r#"{"objects":[{"schema":"main","name":"item_names","kind":"view"},{"schema":"main","name":"items","kind":"table"},{"schema":"other","name":"items","kind":"table"}]}"#;
    pub(in super::super::super) const OPEN_KINDS: &str = r#"{"grid":{"columns":["h","uh","d","dbl","f","ok","day","tm","ttz","ts","tsz","tns","tms","tss","iv","u","b","bits","m","l","a","s","mp","un","j","big","note"],"rows":[[{"kind":"text","text":"-170141183460469231731687303715884105728"},{"kind":"text","text":"340282366920938463463374607431768211455"},{"kind":"text","text":"-1234567890123456789012345678.0123456789"},{"kind":"text","text":"0.1"},{"kind":"text","text":"0.1"},{"kind":"text","text":"true"},{"kind":"text","text":"2024-02-29"},{"kind":"text","text":"13:00:00.123456"},{"kind":"text","text":"13:00:00+03"},{"kind":"text","text":"2024-02-29T13:00:00.123456Z"},{"kind":"text","text":"2024-02-29T10:00:00.5Z"},{"kind":"text","text":"2024-02-29T13:00:00.123456789Z"},{"kind":"text","text":"2024-02-29T13:00:00.123Z"},{"kind":"text","text":"2024-02-29T13:00:00Z"},{"kind":"text","text":"1 year 2 months 3 days 04:05:06.789"},{"kind":"text","text":"0628ec47-f46f-4904-8646-92142f864841"},{"kind":"blob","text":"ff00"},{"kind":"text","text":"10110"},{"kind":"text","text":"ok"},{"kind":"text","text":"[NULL, 170141183460469231731687303715884105727]"},{"kind":"text","text":"[1, 2, 3]"},{"kind":"text","text":"{'a': 1, 'b c': z}"},{"kind":"text","text":"{k=170141183460469231731687303715884105727}"},{"kind":"text","text":"x"},{"kind":"text","text":"{\"a\": {\"b\": 18446744073709551616}}"},{"kind":"text","text":"123456789012345678901234567890123456789012345678901234567890"},{"kind":"text","text":"tab\there"}],[{"kind":"text","text":"0"},{"kind":"text","text":"0"},{"kind":"text","text":"0.0000000000"},{"kind":"text","text":"nan"},{"kind":"text","text":"inf"},{"kind":"text","text":"false"},{"kind":"text","text":"infinity"},{"kind":"text","text":"00:00:00"},{"kind":"text","text":"00:00:00+00"},{"kind":"text","text":"infinity"},{"kind":"text","text":"-infinity"},{"kind":"text","text":"1970-01-01T00:00:00Z"},{"kind":"text","text":"1970-01-01T00:00:00Z"},{"kind":"text","text":"1970-01-01T00:00:00Z"},{"kind":"text","text":"00:00:00"},{"kind":"text","text":"81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9"},{"kind":"blob","text":""},{"kind":"text","text":"0"},{"kind":"text","text":"sad"},{"kind":"text","text":"[]"},{"kind":"text","text":"[NULL, NULL, NULL]"},{"kind":"text","text":"{'a': NULL, 'b c': NULL}"},{"kind":"text","text":"{}"},{"kind":"text","text":"7"},{"kind":"text","text":"null"},{"kind":"text","text":"-1"},{"kind":"null","text":""}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const OPEN_ITEMS: &str = r#"{"grid":{"columns":["id","name","price","twice"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"bir"},{"kind":"text","text":"12.50"},{"kind":"text","text":"2"}],[{"kind":"text","text":"2"},{"kind":"text","text":"iki"},{"kind":"text","text":"3.00"},{"kind":"text","text":"4"}],[{"kind":"text","text":"3"},{"kind":"text","text":"=1+2"},{"kind":"text","text":"0.10"},{"kind":"text","text":"6"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const OPEN_UNICODE: &str =
        r#"{"grid":{"columns":["Adı","fiyat"],"rows":[[{"kind":"text","text":"çay"},{"kind":"text","text":"3.50"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const QUERY: &str = r#"{"grid":{"columns":["id","name"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"bir"}],[{"kind":"text","text":"2"},{"kind":"text","text":"iki"}],[{"kind":"text","text":"3"},{"kind":"text","text":"=1+2"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":15}"#;
    pub(in super::super::super) const EXPLAIN: &str = r#"{"grid":{"columns":["explain"],"rows":[[{"kind":"text","text":"╭─ Projection ──────────╮"}],[{"kind":"text","text":"│ Projections: id,      │"}],[{"kind":"text","text":"│              name,    │"}],[{"kind":"text","text":"│              price,   │"}],[{"kind":"text","text":"│              twice    │"}],[{"kind":"text","text":"│ ~1 row                │"}],[{"kind":"text","text":"╰───────────┬───────────╯"}],[{"kind":"text","text":"╭─ Seq Scan ┴───────────╮"}],[{"kind":"text","text":"│ Table: app.main.items │"}],[{"kind":"text","text":"│ Type: Sequential Scan │"}],[{"kind":"text","text":"│ Projections: id,      │"}],[{"kind":"text","text":"│              name,    │"}],[{"kind":"text","text":"│              price    │"}],[{"kind":"text","text":"│ Filters: id = 1       │"}],[{"kind":"text","text":"│ ~1 row                │"}],[{"kind":"text","text":"╰───────────────────────╯"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":13}"#;
    pub(in super::super::super) const STRUCTURE_ORDERS: &str = r#"{"structure":{"relation":{"schema":"main","name":"orders","kind":"table"},"columns":[{"name":"id","data_type":"INTEGER","nullable":false,"primary_key":2,"identity":false,"generated":false},{"name":"item_id","data_type":"INTEGER","nullable":false,"primary_key":1,"identity":false,"generated":false}],"constraints":[{"name":"orders_id_not_null","kind":"Not null","definition":{"text":"NOT NULL","truncated":false}},{"name":"orders_item_id_id_fkey","kind":"Foreign key","definition":{"text":"FOREIGN KEY (item_id) REFERENCES items(id)","truncated":false}},{"name":"orders_item_id_id_pkey","kind":"Primary key","definition":{"text":"PRIMARY KEY(item_id, id)","truncated":false}},{"name":"orders_item_id_not_null","kind":"Not null","definition":{"text":"NOT NULL","truncated":false}}],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    pub(in super::super::super) const STRUCTURE_UNICODE: &str = r#"{"structure":{"relation":{"schema":"şema","name":"Ürün","kind":"table"},"columns":[{"name":"Adı","data_type":"VARCHAR","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"fiyat","data_type":"DECIMAL(10,2)","nullable":true,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    /// What the companion answers to a request it cannot read.
    pub(in super::super::super) const INVALID_REQUEST: &str = r#"{"error":"Invalid database request."}"#;
    /// The CSV export of `main.items`, framed as for every engine: the rows of `OPEN_ITEMS`, with the value that looks
    /// like a formula quoted so a spreadsheet does not run it.
    pub(in super::super::super) const ITEMS_CSV: &str = "id,name,price,twice\n1,bir,12.50,2\n2,iki,3.00,4\n3,'=1+2,0.10,6\n";
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use super::captured::*;

    const FILE: &str = "/data/shop.duckdb";

    fn endpoint() -> Endpoint {
        Endpoint::duckdb(Path::new(FILE)).unwrap()
    }

    fn table() -> RemoteRelation {
        RemoteRelation { schema: "main".into(), name: "items".into(), kind: "table".into() }
    }

    /// The request the app builds for each operation, as its callers build it: no password and no CA.
    fn built<'a>(operation: &'static str, endpoint: &'a Endpoint, relation: &'a RemoteRelation, browse: &'a BrowseRequest) -> Request<'a> {
        let object = match operation {
            "lookup-object" | "open-object" | "relation-structure" | "native-export-csv" => Some(relation),
            _ => None,
        };
        let mut request = Request::new(operation, endpoint, "", None, object);
        match operation {
            "search-objects" => request.object_search = Some(ObjectSearch { query: "ite" }),
            "open-object" | "native-export-csv" => request.browse = Some(browse),
            "query" | "explain" | "native-export-jsonl" => request.sql = Some("SELECT id FROM items WHERE id = {{key}}"),
            _ => {}
        }
        request
    }

    fn blocked(request: Request<'_>) {
        let mut written = Vec::new();
        assert_eq!(send_request(&mut written, &request), Err(ProbeError::Rejected), "{}", request.operation);
        assert!(written.is_empty());
        let result = run_with_driver_tracked(Path::new(""), request, &QueryCancellation::default(), PROBE_TIMEOUT, PROBE_RESPONSE_BYTES);
        assert_eq!(result, Err(DriverRunError::BeforeRequest(ProbeError::Rejected)));
    }

    #[test]
    fn duckdb_requests_admit_exactly_the_companion_reads() {
        let endpoint = endpoint();
        let lookup = RemoteRelation { kind: String::new(), ..table() };
        let relation = table();
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "name".into(), value: "bir".into() }],
            sorts: vec![BrowseSort { column: "big".into(), descending: true }],
            search: Some("ok".into()),
            ..BrowseRequest::default()
        };
        for operation in OPERATIONS {
            let relation = if operation == "lookup-object" { &lookup } else { &relation };
            let request = built(operation, &endpoint, relation, &browse);
            let mut written = Vec::new();
            send_request(&mut written, &request).unwrap_or_else(|error| panic!("{operation}: {error:?}"));
            let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(wire["operation"], operation);
            // The source is the file and the read-only flag, exactly, in this order.
            assert_eq!(wire["source"], serde_json::json!({"engine": "duckdb", "path": FILE, "read_only": true}));
            let text = String::from_utf8(written).unwrap();
            assert!(text.contains(r#""source":{"engine":"duckdb","path":"/data/shop.duckdb","read_only":true}"#), "{text}");
        }
        // Views open, describe and export as tables do; a schema other than `main` is just a schema.
        for (schema, kind) in [("main", "view"), ("other", "table"), ("şema", "table")] {
            let relation = RemoteRelation { schema: schema.into(), kind: kind.into(), ..table() };
            for operation in ["open-object", "relation-structure", "native-export-csv", "native-export-jsonl", "sql-catalog"] {
                let request = Request::new(operation, &endpoint, "", None, Some(&relation));
                assert_eq!(request.validate_wire(), Ok(()), "{operation} {schema} {kind}");
            }
        }
        // A bound query carries its values.
        let values = BTreeMap::from([("key".into(), SqlParameter::Integer(1))]);
        let mut query = built("query", &endpoint, &relation, &browse);
        query.parameters = Some(wire_parameters(&values).unwrap());
        assert_eq!(query.validate_wire(), Ok(()));
        // A server engine's source is unchanged: it never names a file.
        let server = Endpoint::parse_for(Engine::Postgres, "reader@db.example app").unwrap();
        let mut written = Vec::new();
        send_request(&mut written, &Request::new("verify-profile", &server, "fixture-only", None, None)).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert!(wire["source"].get("path").is_none());
        assert_eq!(wire["source"]["host"], "db.example");
    }

    #[test]
    fn duckdb_refuses_every_other_request_before_the_companion_starts() {
        let endpoint = endpoint();
        let relation = table();
        let browse = BrowseRequest::default();
        // Writes, recovery, scripts, imports, transfers, migrations, comparisons, session views and relationships are
        // not offered for DuckDB.
        for operation in [
            "object-relationships",
            "plan",
            "apply",
            "check-row-edits",
            "native-sql-write-review",
            "native-sql-write-apply",
            "native-query-script",
            "diagnose-query",
            "native-postgres-backup",
            "native-mysql-backup",
            "native-postgres-restore-review",
            "native-schema-names",
            "native-schema-snapshot",
            "native-data-snapshot",
            "native-data-scan",
            "native-data-probe",
            "native-import-inspect",
            "native-import-preview",
            "native-import-apply",
            "native-data-transfer",
            "native-migration-review",
            "native-migration-apply",
            "session-activity",
            "native-postgres-session-activity",
            "connection-diagnostics",
        ] {
            blocked(Request::new(operation, &endpoint, "", None, Some(&relation)));
            blocked(Request::new(operation, &endpoint, "", None, None));
        }
        // Nothing but the file: no server, account, password, transport or route, and never writable. The serializer
        // writes only the path for DuckDB, so each of these would otherwise vanish on the wire.
        for mutate in [
            |request: &mut Request<'_>| request.source.read_only = false,
            |request: &mut Request<'_>| request.source.path = None,
            |request: &mut Request<'_>| request.source.path = Some("shop.duckdb"),
            |request: &mut Request<'_>| request.source.path = Some("/data/a\0b.duckdb"),
            |request: &mut Request<'_>| request.source.host = "db.example",
            |request: &mut Request<'_>| request.source.port = 5432,
            |request: &mut Request<'_>| request.source.database = "other",
            |request: &mut Request<'_>| request.source.user = "reader",
            |request: &mut Request<'_>| request.source.password = "fixture-only",
            |request: &mut Request<'_>| request.source.ca_certificate_pem = Some("fixture CA"),
            |request: &mut Request<'_>| request.source.client_certificate_pem = Some("fixture"),
            |request: &mut Request<'_>| request.source.client_private_key_pem = Some("fixture"),
            |request: &mut Request<'_>| request.source.client_identity_required = true,
            |request: &mut Request<'_>| request.source.ssh_bastion = Some("fixture"),
            |request: &mut Request<'_>| request.source.mysql_session_time_zone = Some("+00:00"),
            |request: &mut Request<'_>| request.write_environment = Some(WriteEnvironment::Development),
            |request: &mut Request<'_>| request.native_review = Some(WriteEnvironment::Development),
            |request: &mut Request<'_>| request.reviewed_change_digest = Some("fixture"),
            |request: &mut Request<'_>| request.schema_name = Some("main"),
            |request: &mut Request<'_>| request.sql_cursor = Some(0),
            |request: &mut Request<'_>| request.sql_span = Some(SqlSpan { start: 0, end: 1 }),
            |request: &mut Request<'_>| request.object_search = Some(ObjectSearch { query: "ite" }),
        ] as [fn(&mut Request<'_>); 22]
        {
            for operation in ["verify-profile", "query"] {
                let mut request = built(operation, &endpoint, &relation, &browse);
                mutate(&mut request);
                blocked(request);
            }
        }
        let long = format!("/{}", "a".repeat(super::super::super::endpoint::MAX_DUCKDB_PATH_BYTES));
        let mut request = built("verify-profile", &endpoint, &relation, &browse);
        request.source.path = Some(&long);
        blocked(request);
        // A path never travels for a server engine.
        let server = Endpoint::parse_for(Engine::Postgres, "reader@db.example app").unwrap();
        let mut request = Request::new("verify-profile", &server, "fixture-only", None, None);
        request.source.path = Some(FILE);
        blocked(request);
        // A query needs its statement, and only reads take one.
        let mut query = built("query", &endpoint, &relation, &browse);
        query.sql = None;
        blocked(query);
        for sql in ["", "   ", "SELECT 1\0"] {
            let mut query = built("query", &endpoint, &relation, &browse);
            query.sql = Some(sql);
            blocked(query);
        }
        let oversized = "x".repeat(MAX_SQL_BYTES + 1);
        let mut query = built("query", &endpoint, &relation, &browse);
        query.sql = Some(&oversized);
        blocked(query);
        let empty = BTreeMap::new();
        let mut query = built("query", &endpoint, &relation, &browse);
        query.parameters = Some(wire_parameters(&empty).unwrap());
        blocked(query);
        let mut objects = built("objects", &endpoint, &relation, &browse);
        objects.sql = Some("SELECT 1");
        blocked(objects);
        // Each operation takes only its own input.
        let paged = BrowseRequest { page: 2, ..BrowseRequest::default() };
        let mut export = built("native-export-csv", &endpoint, &relation, &paged);
        export.browse = Some(&paged);
        blocked(export);
        let mut structure = built("relation-structure", &endpoint, &relation, &browse);
        structure.browse = Some(&browse);
        blocked(structure);
        // Only tables and views exist in a DuckDB catalog here.
        for kind in ["materialized view", "foreign table", "dictionary", ""] {
            let other = RemoteRelation { kind: kind.into(), ..table() };
            blocked(Request::new("open-object", &endpoint, "", None, Some(&other)));
        }
        // Browse rules: page numbers only, at most five distinct sorts and filters, bounded terms.
        let duplicate_sorts = BrowseRequest {
            sorts: vec![BrowseSort { column: "id".into(), descending: false }, BrowseSort { column: "id".into(), descending: true }],
            ..BrowseRequest::default()
        };
        let too_many = BrowseRequest {
            filters: (0..6).map(|index| BrowseFilter { column: format!("c{index}"), value: "x".into() }).collect(),
            ..BrowseRequest::default()
        };
        let long_term = BrowseRequest { search: Some("x".repeat(TERM_BYTES + 1)), ..BrowseRequest::default() };
        let far = BrowseRequest { page: 1_000_001, ..BrowseRequest::default() };
        let cursor = BrowseRequest {
            page: 1,
            cursors: vec![Some(serde_json::from_str::<TimeCursor>(r#"{"time":"2024-01-01","skip":0}"#).unwrap())],
            ..BrowseRequest::default()
        };
        for rules in [&duplicate_sorts, &too_many, &long_term, &far, &cursor] {
            let mut open = built("open-object", &endpoint, &relation, rules);
            open.browse = Some(rules);
            blocked(open);
        }
        let long_search = "x".repeat(SEARCH_BYTES + 1);
        let mut search = built("search-objects", &endpoint, &relation, &browse);
        search.object_search = Some(ObjectSearch { query: &long_search });
        blocked(search);
    }

    #[test]
    fn real_duckdb_replies_pass_the_app_checks() {
        let objects = parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::DuckDb).unwrap();
        assert!(objects.relations.iter().any(|relation| relation.schema == "main" && relation.name == "item_names" && relation.kind == "view"));
        assert!(objects.relations.iter().any(|relation| relation.schema == "şema" && relation.name == "Ürün"));
        // The same name in two schemas is two relations.
        assert_eq!(objects.relations.iter().filter(|relation| relation.name == "items").count(), 2);
        assert!(objects.relations.iter().all(|relation| matches!(relation.kind.as_str(), "table" | "view")));
        // A search reply has the catalog's shape, within its own limit: `ite` finds the view and both `items` tables.
        let found = parse_response::<CatalogReply>(SEARCH.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().with_limit(Engine::DuckDb, 100).unwrap();
        let found: Vec<_> = found.relations.iter().map(|relation| (relation.schema.as_str(), relation.name.as_str(), relation.kind.as_str())).collect();
        assert_eq!(found, [("main", "item_names", "view"), ("main", "items", "table"), ("other", "items", "table")]);
        // A kind DuckDB does not have is refused.
        let other_kind = OBJECTS.replace(r#""name":"item_names","kind":"view""#, r#""name":"item_names","kind":"materialized view""#);
        assert!(parse_response::<CatalogReply>(other_kind.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::DuckDb).is_err());
        // A lookup that finds nothing is an empty reply.
        let missing = parse_response::<CatalogReply>(LOOKUP_MISSING.as_bytes(), PROBE_RESPONSE_BYTES).unwrap().into_catalog(Engine::DuckDb).unwrap();
        assert!(missing.relations.is_empty() && !missing.more);
        // An unreadable request is refused, not misread.
        assert_eq!(parse_response::<Verification>(INVALID_REQUEST.as_bytes(), PROBE_RESPONSE_BYTES).err(), Some(ProbeError::Rejected));

        // Relations of `main` are reachable without a schema; no other schema's are.
        let catalog = parse_response::<SqlCatalogReply>(SQL_CATALOG.as_bytes(), GRID_RESPONSE_BYTES).unwrap().sql_catalog.validate(Engine::DuckDb).unwrap();
        assert_eq!(catalog.tables.len(), 8);
        assert!(catalog.tables.iter().all(|table| table.unqualified_visible == (table.schema == "main")));
        assert!(catalog.tables.iter().any(|table| table.name == "kinds" && table.columns.len() == 27));
        let elsewhere = SQL_CATALOG.replace(r#""columns":["id","label"]"#, r#""columns":["id","label"],"unqualified_visible":true"#);
        assert!(parse_response::<SqlCatalogReply>(elsewhere.as_bytes(), GRID_RESPONSE_BYTES).unwrap().sql_catalog.validate(Engine::DuckDb).is_err());
        // Engines without a search path still refuse the mark.
        assert!(parse_response::<SqlCatalogReply>(SQL_CATALOG.as_bytes(), GRID_RESPONSE_BYTES).unwrap().sql_catalog.validate(Engine::ClickHouse).is_err());

        // DuckDB's plan is its box drawing, one text row per line under `explain`: the grid shows it as it is, and it is
        // not mistaken for a PostgreSQL plan.
        let SqlOutcome::Preview(plan) = parse_response::<SqlPreviewReply>(EXPLAIN.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(true, false).unwrap()
        else {
            panic!("plan rows")
        };
        assert_eq!(plan.columns, ["explain"]);
        assert_eq!(plan.rows.len(), 16);
        assert!(plan.rows.iter().all(|row| matches!(&row[..], [Cell::Text { complete: true, .. }])));
        assert_eq!(plan.rows[8][0], Cell::Text { value: "│ Table: app.main.items │".into(), complete: true });
        assert!(super::super::super::query_plan::Plan::postgres(&plan).is_none());

        // Every type DuckDB has arrives as text the app shows as it is, BLOB as bytes and NULL as null. The first row
        // holds extreme values, the second the edge ones: zero, an empty blob, NaN, infinities and a null.
        let page = parse_response::<GridReply>(OPEN_KINDS.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
        assert_eq!(page.columns.len(), 27);
        assert_eq!(page.rows.len(), 2);
        let column = |name: &str| page.columns.iter().position(|column| column == name).unwrap();
        let text = |value: &str| Cell::Text { value: value.into(), complete: true };
        let (first, second) = (&page.rows[0], &page.rows[1]);
        assert_eq!(first[column("h")], text("-170141183460469231731687303715884105728"));
        assert_eq!(first[column("uh")], text("340282366920938463463374607431768211455"));
        assert_eq!(first[column("d")], text("-1234567890123456789012345678.0123456789"));
        assert_eq!(first[column("tsz")], text("2024-02-29T10:00:00.5Z"));
        assert_eq!(first[column("tns")], text("2024-02-29T13:00:00.123456789Z"));
        assert_eq!(first[column("b")], Cell::Blob { length: 2, prefix: vec![0xff, 0x00] });
        assert_eq!(first[column("s")], text("{'a': 1, 'b c': z}"));
        assert_eq!(first[column("note")], text("tab\there"));
        assert_eq!(second[column("b")], Cell::Blob { length: 0, prefix: Vec::new() });
        assert_eq!(second[column("dbl")], text("nan"));
        assert_eq!(second[column("f")], text("inf"));
        assert_eq!(second[column("day")], text("infinity"));
        assert_eq!(second[column("ts")], text("infinity"));
        assert_eq!(second[column("tsz")], text("-infinity"));
        assert_eq!(second[column("note")], Cell::Null);
        // A plain table: DECIMAL keeps its scale and a generated column is read like any other.
        let page = parse_response::<GridReply>(OPEN_ITEMS.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
        assert_eq!(page.columns, ["id", "name", "price", "twice"]);
        assert_eq!(page.rows[1], [text("2"), text("iki"), text("3.00"), text("4")]);
        // Names outside ASCII stay as stored.
        let page = parse_response::<GridReply>(OPEN_UNICODE.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
        assert_eq!(page.columns, ["Adı", "fiyat"]);
        assert_eq!(page.rows, [vec![text("çay"), text("3.50")]]);
        // A query answers rows in its own order, with its elapsed time; a value that looks like a formula is just text.
        let SqlOutcome::Preview(rows) = parse_response::<SqlPreviewReply>(QUERY.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(false, false).unwrap()
        else {
            panic!("query rows")
        };
        assert_eq!(rows.columns, ["id", "name"]);
        assert_eq!(rows.rows, [vec![text("1"), text("bir")], vec![text("2"), text("iki")], vec![text("3"), text("=1+2")]]);
    }

    #[test]
    fn duckdb_issues_name_the_file() {
        let _english = crate::i18n::LangGuard::set("en");
        for (code, issue) in [
            ("not_duckdb", ReadIssue::NotDuckDb),
            ("unsupported_duckdb_storage", ReadIssue::UnsupportedDuckDbStorage),
            ("duckdb_file_locked", ReadIssue::DuckDbFileLocked),
            ("file_unavailable", ReadIssue::FileUnavailable),
        ] {
            let reply = format!(r#"{{"native_read_issue":{{"code":"{code}"}}}}"#);
            assert_eq!(parse_response::<Verification>(reply.as_bytes(), PROBE_RESPONSE_BYTES).err(), Some(ProbeError::ReadIssue(issue)));
            assert!(issue.label().contains("DuckDB"), "{code}");
        }
        // The companion's other codes keep their meaning for DuckDB.
        for (code, expected) in [
            ("timeout", ProbeError::TimedOut),
            ("cancelled", ProbeError::Cancelled),
            ("failed", ProbeError::ReadIssue(ReadIssue::Failed)),
            ("syntax_error", ProbeError::ReadIssue(ReadIssue::SyntaxError)),
            ("permission_denied", ProbeError::ReadIssue(ReadIssue::PermissionDenied)),
        ] {
            let reply = format!(r#"{{"native_read_issue":{{"code":"{code}"}}}}"#);
            assert_eq!(parse_response::<Verification>(reply.as_bytes(), PROBE_RESPONSE_BYTES).err(), Some(expected), "{code}");
        }
        // A refusal is DuckDB's, not a database account's: the file is read-only and sealed off from everything else.
        let refused = super::super::duckdb_issue(ProbeError::ReadIssue(ReadIssue::PermissionDenied));
        assert_eq!(refused, ProbeError::ReadIssue(ReadIssue::DuckDbRefused));
        let ProbeError::ReadIssue(issue) = refused else { unreachable!() };
        assert!(issue.label().starts_with("DuckDB refused this.") && !issue.label().contains("account"));
        assert_eq!(super::super::duckdb_issue(ProbeError::ReadIssue(ReadIssue::SyntaxError)), ProbeError::ReadIssue(ReadIssue::SyntaxError));
        // The name is the app's own: the companion cannot send it.
        assert!(
            parse_response::<Verification>(br#"{"native_read_issue":{"code":"duck_db_refused"}}"#, PROBE_RESPONSE_BYTES)
                .is_err_and(|error| error != ProbeError::ReadIssue(ReadIssue::DuckDbRefused))
        );
    }
}
