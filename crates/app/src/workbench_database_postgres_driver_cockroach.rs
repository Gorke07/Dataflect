//! The fixed native protocol surface for CockroachDB: reads only.
//!
//! CockroachDB speaks the PostgreSQL wire protocol, and the companion answers it with its PostgreSQL code where that
//! was verified against CockroachDB, and with CockroachDB's own catalog SQL elsewhere. It admits exactly the
//! operations below (`native_cockroach` in the companion's `request.rs`), over a read-only, direct, password
//! connection. Every other request for CockroachDB, including every write, is refused here before the companion
//! starts, so no path the companion would refuse is ever half-offered.

use super::*;

/// The operations the companion answers for CockroachDB.
pub(super) const OPERATIONS: [&str; 12] = [
    "verify-profile",
    "objects",
    "lookup-object",
    "search-objects",
    "open-object",
    "query",
    "explain",
    "relation-structure",
    "object-relationships",
    "sql-catalog",
    "native-export-csv",
    "native-export-jsonl",
];

/// The longest search text the companion accepts.
const SEARCH_BYTES: usize = 1024;
/// The longest filter value or grid search, in bytes.
const TERM_BYTES: usize = 256;

impl BrowseRequest {
    /// The settings the companion accepts for a CockroachDB relation: page numbers only, as no CockroachDB relation is
    /// read newest first, and at most five filters and sorts on distinct, named columns.
    fn valid_cockroach(&self) -> bool {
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
    /// Admit a CockroachDB request only when it is one of [`OPERATIONS`] in the shape the companion answers.
    pub(super) fn validate_cockroach_wire(&self) -> Result<(), ProbeError> {
        let source = &self.source;
        // A read-only, direct password connection: no SSH route, no client certificate, nothing to write with.
        if source.engine != "cockroach"
            || !source.read_only
            || source.ssh_bastion.is_some()
            || !source.ssh_jumps.is_empty()
            || !source.ssh_auth.is_empty()
            || source.ssh_master.is_some()
            || source.client_identity_required
            || source.client_certificate_pem.is_some()
            || source.client_private_key_pem.is_some()
            || source.mysql_session_time_zone.is_some()
            || source.port == 0
            || !super::super::valid_endpoint_host(source.host)
            || source.ca_certificate_pem.is_some_and(|ca| ca.trim().is_empty() || ca.len() > MAX_CA_BYTES)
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
        let relation = |relation| valid_relation(Engine::Cockroach, relation);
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
            "open-object" => self.object.is_some_and(relation) && self.browse.is_none_or(BrowseRequest::valid_cockroach),
            "relation-structure" => self.object.is_some_and(relation) && self.browse.is_none(),
            "object-relationships" => self.object.is_some_and(relation) && self.browse.is_none(),
            "query" | "explain" => self.object.is_none() && self.browse.is_none() && sql,
            _ if self.sql.is_some() => self.object.is_none() && self.browse.is_none() && sql,
            // An export of a relation starts at its first row, with the grid's filters, sorts and search.
            _ => self.object.is_some_and(relation) && self.browse.is_none_or(|browse| browse.page == 0 && browse.valid_cockroach()),
        };
        if allowed { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// Replies of the real companion against CockroachDB v25.4.24, captured from the live fixture of
/// `crates/driver/tests/live_cockroach.rs` and kept unedited, so the app's checks are tested against what it really
/// receives.
#[cfg(test)]
pub(in super::super::super) mod captured {
    pub(in super::super::super) const OBJECTS: &str = r#"{"objects":[{"schema":"public","name":"item_mv","kind":"materialized view"},{"schema":"public","name":"item_names","kind":"view"},{"schema":"public","name":"items","kind":"table"},{"schema":"public","name":"nopk","kind":"table"},{"schema":"public","name":"orders","kind":"table"},{"schema":"public","name":"pairs","kind":"table"},{"schema":"şema","name":"Ürün","kind":"table"}]}"#;
    pub(in super::super::super) const SQL_CATALOG: &str = r#"{"sql_catalog":{"tables":[{"schema":"public","name":"item_mv","columns":["id"],"unqualified_visible":true},{"schema":"public","name":"item_names","columns":["id","name"],"unqualified_visible":true},{"schema":"public","name":"items","columns":["id","name","total","m","doc","tags","u","price","at","span","addr","raw"],"unqualified_visible":true},{"schema":"public","name":"nopk","columns":["name","qty"],"unqualified_visible":true},{"schema":"public","name":"orders","columns":["id","item_id","note"],"unqualified_visible":true},{"schema":"public","name":"pairs","columns":["a","b","v"],"unqualified_visible":true},{"schema":"şema","name":"Ürün","columns":["Adı","fiyat"]}],"truncated":false}}"#;
    pub(in super::super::super) const EXPLAIN: &str = r#"{"grid":{"columns":["info"],"rows":[[{"kind":"text","text":"distribution: local"}],[{"kind":"text","text":"vectorized: true"}],[{"kind":"text","text":""}],[{"kind":"text","text":"• scan"}],[{"kind":"text","text":"  estimated row count: 1 (50% of the table; stats collected 25 minutes ago)"}],[{"kind":"text","text":"  table: items@items_pkey"}],[{"kind":"text","text":"  spans: [/1 - /1]"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":3}"#;
    pub(in super::super::super) const OPEN_NOPK: &str = r#"{"grid":{"columns":["name","qty"],"rows":[[{"kind":"text","text":"a"},{"kind":"text","text":"1"}],[{"kind":"text","text":"b"},{"kind":"text","text":"2"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const OPEN_ITEMS: &str = r#"{"grid":{"columns":["id","name","total","m","doc","tags","u","price","at","span","addr","raw"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"bir"},{"kind":"text","text":"2"},{"kind":"text","text":"ok"},{"kind":"text","text":"{\"a\": 1}"},{"kind":"text","text":"{x,y}"},{"kind":"text","text":"0628ec47-f46f-4904-8646-92142f864841"},{"kind":"text","text":"12.50"},{"kind":"text","text":"2024-02-29T10:00:00Z"},{"kind":"text","text":"1 day 02:00:00"},{"kind":"text","text":"10.0.0.1"},{"kind":"blob","text":"0102"}],[{"kind":"text","text":"2"},{"kind":"text","text":"iki"},{"kind":"text","text":"4"},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"text","text":"81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9"},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""},{"kind":"null","text":""}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const OPEN_MV: &str =
        r#"{"grid":{"columns":["id"],"rows":[[{"kind":"text","text":"1"}],[{"kind":"text","text":"2"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const QUERY: &str = r#"{"grid":{"columns":["id","name"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"bir"}],[{"kind":"text","text":"2"},{"kind":"text","text":"iki"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":1}"#;
    pub(in super::super::super) const STRUCTURE_ITEMS: &str = r#"{"structure":{"relation":{"schema":"public","name":"items","kind":"table"},"columns":[{"name":"id","data_type":"bigint","nullable":false,"primary_key":1,"identity":false,"generated":false},{"name":"name","data_type":"text","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"total","data_type":"bigint","nullable":true,"default":{"text":"id * 2","truncated":false},"primary_key":0,"identity":false,"generated":true},{"name":"m","data_type":"mood","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"doc","data_type":"jsonb","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"tags","data_type":"text[]","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"u","data_type":"uuid","nullable":true,"default":{"text":"gen_random_uuid()","truncated":false},"primary_key":0,"identity":false,"generated":false},{"name":"price","data_type":"numeric(10,2)","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"at","data_type":"timestamp with time zone","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"span","data_type":"interval","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"addr","data_type":"inet","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"raw","data_type":"bytea","nullable":true,"primary_key":0,"identity":false,"generated":false}],"constraints":[{"name":"items_pkey","kind":"Primary key","definition":{"text":"PRIMARY KEY (id ASC)","truncated":false}},{"name":"items_u","kind":"Unique","definition":{"text":"UNIQUE (u ASC)","truncated":false}}],"indexes":[{"name":"items_pkey","kind":"Primary","method":"prefix","position":1,"key_part":{"text":"id","truncated":false},"details":"Ascending, NULLs first"},{"name":"items_doc","kind":"Index","method":"inverted","position":1,"key_part":{"text":"doc","truncated":false},"details":""},{"name":"items_lower","kind":"Index","method":"prefix","position":1,"key_part":{"text":"(lower(name))","truncated":false},"details":"Expression, Ascending, NULLs first"},{"name":"items_name_idx","kind":"Index","method":"prefix","position":1,"key_part":{"text":"name","truncated":false},"details":"Descending, NULLs last, Partial","predicate":{"text":"price \u003e 0","truncated":false}},{"name":"items_name_idx","kind":"Index","method":"prefix","position":2,"key_part":{"text":"price","truncated":false},"details":"Ascending, NULLs first, Partial","predicate":{"text":"price \u003e 0","truncated":false}},{"name":"items_name_idx","kind":"Index","method":"prefix","position":3,"key_part":{"text":"m","truncated":false},"details":"Included column, Partial","predicate":{"text":"price \u003e 0","truncated":false}},{"name":"items_u","kind":"Unique","method":"prefix","position":1,"key_part":{"text":"u","truncated":false},"details":"Ascending, NULLs first"}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    pub(in super::super::super) const STRUCTURE_NOPK: &str = r#"{"structure":{"relation":{"schema":"public","name":"nopk","kind":"table"},"columns":[{"name":"name","data_type":"text","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"qty","data_type":"bigint","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"rowid","data_type":"bigint","nullable":false,"default":{"text":"unique_rowid()","truncated":false},"primary_key":1,"identity":false,"generated":false,"hidden":true}],"constraints":[{"name":"nopk_pkey","kind":"Primary key","definition":{"text":"PRIMARY KEY (rowid ASC)","truncated":false}}],"indexes":[{"name":"nopk_pkey","kind":"Primary","method":"prefix","position":1,"key_part":{"text":"rowid","truncated":false},"details":"Ascending, NULLs first"}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    pub(in super::super::super) const STRUCTURE_MV: &str = r#"{"structure":{"relation":{"schema":"public","name":"item_mv","kind":"materialized view"},"columns":[{"name":"id","data_type":"bigint","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"rowid","data_type":"bigint","nullable":false,"default":{"text":"unique_rowid()","truncated":false},"primary_key":1,"identity":false,"generated":false,"hidden":true}],"constraints":[],"indexes":[{"name":"item_mv_pkey","kind":"Primary","method":"prefix","position":1,"key_part":{"text":"rowid","truncated":false},"details":"Ascending, NULLs first"}],"definition":{"text":"SELECT id FROM app.public.items","truncated":false},"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false}}"#;
    pub(in super::super::super) const RELATIONSHIPS_ORDERS: &str = r#"{"snapshot":{"engine":"cockroach","tables":[{"object":{"schema":"public","name":"orders","kind":"table"},"columns":[],"facets":{},"foreign_keys":[{"name":"orders_item_id_fkey","target_schema":"public","target_name":"items","columns":[{"from":"item_id","to":"id"}],"on_update":"NO ACTION","on_delete":"NO ACTION","match":"SIMPLE"}]},{"object":{"schema":"public","name":"items","kind":"table"},"columns":[],"facets":{},"foreign_keys":[]}]}}"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use super::captured::*;

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::Cockroach, "reader@crdb.example:26257 app").unwrap()
    }

    fn table() -> RemoteRelation {
        RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() }
    }

    /// The request the app builds for each operation, as its callers build it.
    fn built<'a>(operation: &'static str, endpoint: &'a Endpoint, relation: &'a RemoteRelation, browse: &'a BrowseRequest) -> Request<'a> {
        let object = match operation {
            "lookup-object" | "open-object" | "relation-structure" | "object-relationships" | "native-export-csv" => Some(relation),
            _ => None,
        };
        let mut request = Request::new(operation, endpoint, "fixture-only", Some("fixture CA"), object);
        match operation {
            "search-objects" => request.object_search = Some(ObjectSearch { query: "ite" }),
            "open-object" | "native-export-csv" => request.browse = Some(browse),
            "query" | "explain" | "native-export-jsonl" => request.sql = Some("SELECT id FROM public.items WHERE id = {{key}}"),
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
    fn cockroach_requests_admit_exactly_the_companion_reads() {
        let endpoint = endpoint();
        let lookup = RemoteRelation { kind: String::new(), ..table() };
        let relation = table();
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "name".into(), value: "bir".into() }],
            sorts: vec![BrowseSort { column: "price".into(), descending: true }],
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
            assert_eq!(wire["source"]["engine"], "cockroach");
            assert_eq!(wire["source"]["read_only"], true);
        }
        // Views and materialized views open, describe and export as tables do.
        for kind in ["view", "materialized view"] {
            let relation = RemoteRelation { kind: kind.into(), ..table() };
            for operation in ["open-object", "relation-structure", "object-relationships", "native-export-csv", "sql-catalog"] {
                let mut request = Request::new(operation, &endpoint, "fixture-only", None, Some(&relation));
                if operation == "native-export-csv" {
                    request.browse = None;
                }
                assert_eq!(request.validate_wire(), Ok(()), "{operation} {kind}");
            }
        }
        // A bound query carries its values.
        let values = BTreeMap::from([("key".into(), SqlParameter::Integer(1))]);
        let mut query = built("query", &endpoint, &relation, &browse);
        query.parameters = Some(wire_parameters(&values).unwrap());
        assert_eq!(query.validate_wire(), Ok(()));
    }

    #[test]
    fn cockroach_refuses_every_other_request_before_the_companion_starts() {
        let endpoint = endpoint();
        let relation = table();
        let browse = BrowseRequest::default();
        // Writes, recovery, scripts, imports, transfers, migrations, comparisons and session views were not verified
        // against CockroachDB.
        for operation in [
            "plan",
            "apply",
            "check-row-edits",
            "native-sql-write-review",
            "native-sql-write-apply",
            "native-query-script",
            "diagnose-query",
            "native-postgres-backup",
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
            blocked(Request::new(operation, &endpoint, "fixture-only", None, Some(&relation)));
            blocked(Request::new(operation, &endpoint, "fixture-only", None, None));
        }
        for mutate in [
            |request: &mut Request<'_>| request.source.read_only = false,
            |request: &mut Request<'_>| request.source.ssh_bastion = Some("fixture"),
            |request: &mut Request<'_>| request.source.client_identity_required = true,
            |request: &mut Request<'_>| request.source.client_certificate_pem = Some("fixture"),
            |request: &mut Request<'_>| request.source.mysql_session_time_zone = Some("+00:00"),
            |request: &mut Request<'_>| request.source.ca_certificate_pem = Some(" "),
            |request: &mut Request<'_>| request.write_environment = Some(WriteEnvironment::Development),
            |request: &mut Request<'_>| request.schema_name = Some("public"),
            |request: &mut Request<'_>| request.sql_cursor = Some(0),
        ] as [fn(&mut Request<'_>); 9]
        {
            for operation in ["verify-profile", "query"] {
                let mut request = built(operation, &endpoint, &relation, &browse);
                mutate(&mut request);
                blocked(request);
            }
        }
        // A query needs its statement.
        let mut query = built("query", &endpoint, &relation, &browse);
        query.sql = None;
        blocked(query);
        // Each operation takes only its own input.
        let paged = BrowseRequest { page: 2, ..BrowseRequest::default() };
        let mut export = built("native-export-csv", &endpoint, &relation, &paged);
        export.browse = Some(&paged);
        blocked(export);
        let mut structure = built("relation-structure", &endpoint, &relation, &browse);
        structure.browse = Some(&browse);
        blocked(structure);
        let mut objects = built("objects", &endpoint, &relation, &browse);
        objects.sql = Some("SELECT 1");
        blocked(objects);
        let foreign = RemoteRelation { kind: "foreign table".into(), ..table() };
        blocked(Request::new("open-object", &endpoint, "fixture-only", None, Some(&foreign)));
        let sorts = BrowseRequest {
            sorts: vec![BrowseSort { column: "id".into(), descending: false }, BrowseSort { column: "id".into(), descending: true }],
            ..BrowseRequest::default()
        };
        let mut open = built("open-object", &endpoint, &relation, &sorts);
        open.browse = Some(&sorts);
        blocked(open);
    }

    #[test]
    fn real_cockroach_replies_pass_the_app_checks() {
        let objects = parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Cockroach).unwrap();
        assert!(objects.relations.iter().any(|relation| relation.name == "item_mv" && relation.kind == "materialized view"));
        assert!(objects.relations.iter().any(|relation| relation.schema == "şema" && relation.name == "Ürün"));
        assert!(!objects.relations.iter().any(|relation| relation.schema == "crdb_internal"));
        let catalog = parse_response::<SqlCatalogReply>(SQL_CATALOG.as_bytes(), GRID_RESPONSE_BYTES).unwrap().sql_catalog.validate(Engine::Cockroach).unwrap();
        let nopk = catalog.tables.iter().find(|table| table.name == "nopk").unwrap();
        assert_eq!(nopk.columns, ["name", "qty"], "the hidden rowid is not offered for completion");
        // CockroachDB's plan is text rows under `info`: the grid shows it as it is.
        let SqlOutcome::Preview(plan) = parse_response::<SqlPreviewReply>(EXPLAIN.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(true, false).unwrap()
        else {
            panic!("plan rows")
        };
        assert_eq!(plan.columns, ["info"]);
        assert!(super::super::super::query_plan::Plan::postgres(&plan).is_none());
        // Tables and materialized views keyed by a hidden `rowid` never show it; every typed column of `items` reads.
        for (reply, columns) in [
            (OPEN_NOPK, &["name", "qty"][..]),
            (OPEN_MV, &["id"][..]),
            (OPEN_ITEMS, &["id", "name", "total", "m", "doc", "tags", "u", "price", "at", "span", "addr", "raw"][..]),
        ] {
            let page = parse_response::<GridReply>(reply.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
            assert_eq!(page.columns, columns);
        }
        let SqlOutcome::Preview(rows) = parse_response::<SqlPreviewReply>(QUERY.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(false, false).unwrap()
        else {
            panic!("query rows")
        };
        assert_eq!(rows.rows.len(), 2);
    }
}
