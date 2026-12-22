//! The fixed native protocol surface for ClickHouse: reads only.
//!
//! The companion reads ClickHouse over its HTTPS interface with code of its own (`clickhouse.rs`), and every request
//! it sends runs with `readonly=1`, so the server refuses writes as well. It admits exactly the operations below
//! (`native_clickhouse` in the companion's `request.rs`), over a read-only, direct, password connection with verified
//! TLS. Every other request for ClickHouse, including every write, is refused here before the companion starts, so no
//! path the companion would refuse is ever half-offered. ClickHouse has no foreign keys: relationships are not among
//! them, and the interface does not offer the diagram or following a key (`Engine::has_relationships`).

use super::*;

/// The operations the companion answers for ClickHouse.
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
    /// The settings the companion accepts for a ClickHouse relation: page numbers only, and at most five filters and
    /// sorts on distinct, named columns. The companion orders every page by the whole row after these sorts, so pages
    /// stay stable while the data does.
    fn valid_clickhouse(&self) -> bool {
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
    /// Admit a ClickHouse request only when it is one of [`OPERATIONS`] in the shape the companion answers.
    pub(super) fn validate_clickhouse_wire(&self) -> Result<(), ProbeError> {
        let source = &self.source;
        // A read-only, direct password connection: no SSH route, no client certificate, nothing to write with. The
        // user and password travel in HTTP headers, so control characters are refused before the companion would.
        if source.engine != "clickhouse"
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
            || source.user.chars().any(char::is_control)
            || source.password.chars().any(char::is_control)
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
        let relation = |relation| valid_relation(Engine::ClickHouse, relation);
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
            "open-object" => self.object.is_some_and(relation) && self.browse.is_none_or(BrowseRequest::valid_clickhouse),
            "relation-structure" => self.object.is_some_and(relation) && self.browse.is_none(),
            "query" | "explain" => self.object.is_none() && self.browse.is_none() && sql,
            _ if self.sql.is_some() => self.object.is_none() && self.browse.is_none() && sql,
            // An export of a relation starts at its first row, with the grid's filters, sorts and search.
            _ => self.object.is_some_and(relation) && self.browse.is_none_or(|browse| browse.page == 0 && browse.valid_clickhouse()),
        };
        if allowed { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// Replies of the real companion against ClickHouse 25.8.33.6, captured from the fixture of
/// `crates/driver/tests/live_clickhouse.rs` and kept unedited, so the app's checks are tested against what it really
/// receives.
#[cfg(test)]
pub(in super::super::super) mod captured {
    pub(in super::super::super) const OBJECTS: &str = r#"{"objects":[{"schema":"app","name":"heap","kind":"table"},{"schema":"app","name":"item_dict","kind":"dictionary"},{"schema":"app","name":"item_mv","kind":"materialized view"},{"schema":"app","name":"item_names","kind":"view"},{"schema":"app","name":"items","kind":"table"},{"schema":"app","name":"latest","kind":"table"},{"schema":"app","name":"plain","kind":"table"},{"schema":"şema","name":"Ürün","kind":"table"}]}"#;
    pub(in super::super::super) const SEARCH: &str = r#"{"objects":[{"schema":"app","name":"item_dict","kind":"dictionary"},{"schema":"app","name":"item_mv","kind":"materialized view"},{"schema":"app","name":"item_names","kind":"view"},{"schema":"app","name":"items","kind":"table"}]}"#;
    pub(in super::super::super) const SQL_CATALOG: &str = r#"{"sql_catalog":{"tables":[{"schema":"app","name":"heap","columns":["name","qty"]},{"schema":"app","name":"item_dict","columns":["id","name"]},{"schema":"app","name":"item_mv","columns":["id","name"]},{"schema":"app","name":"item_names","columns":["id","name"]},{"schema":"app","name":"items","columns":["id","name","big","wide","exact","price","ratio","small","at","day","tags","list","pair","mood","u","v4","v6","label","doc","note","raw","twice","next"]},{"schema":"app","name":"latest","columns":["k","v","ver"]},{"schema":"app","name":"plain","columns":["id","name","price"]},{"schema":"şema","name":"Ürün","columns":["Adı","fiyat"]}],"truncated":false}}"#;
    pub(in super::super::super) const EXPLAIN: &str = r#"{"grid":{"columns":["explain"],"rows":[[{"kind":"text","text":"Expression ((Project names + Projection))"}],[{"kind":"text","text":"  Expression ((WHERE + Change column names to column identifiers))"}],[{"kind":"text","text":"    ReadFromMergeTree (app.items)"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":2}"#;
    pub(in super::super::super) const QUERY: &str = r#"{"grid":{"columns":["id","name"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"bir"}],[{"kind":"text","text":"2"},{"kind":"text","text":"iki"}],[{"kind":"text","text":"3"},{"kind":"text","text":"=1+2"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":2}"#;
    pub(in super::super::super) const OPEN_ITEMS: &str = r#"{"grid":{"columns":["id","name","big","wide","exact","price","ratio","small","at","day","tags","list","pair","mood","u","v4","v6","label","doc","note","raw"],"rows":[[{"kind":"text","text":"2"},{"kind":"text","text":"iki"},{"kind":"text","text":"0"},{"kind":"text","text":"0"},{"kind":"text","text":"0.0000000000"},{"kind":"text","text":"0.00"},{"kind":"text","text":"nan"},{"kind":"text","text":"inf"},{"kind":"text","text":"1970-01-01T00:00:00.000Z"},{"kind":"text","text":"2024-03-01"},{"kind":"text","text":"{}"},{"kind":"text","text":"[]"},{"kind":"text","text":"{\"a\":0,\"b\":\"\"}"},{"kind":"text","text":"sad"},{"kind":"text","text":"81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9"},{"kind":"text","text":"0.0.0.0"},{"kind":"text","text":"::"},{"kind":"text","text":""},{"kind":"text","text":"{}"},{"kind":"text","text":"tab\there"},{"kind":"text","text":"plain"}],[{"kind":"text","text":"18446744073709551615"},{"kind":"text","text":"bir"},{"kind":"text","text":"115792089237316195423570985008687907853269984665640564039457584007913129639935"},{"kind":"text","text":"-170141183460469231731687303715884105728"},{"kind":"text","text":"-1234567890123456789012345678.0123456789"},{"kind":"text","text":"12.50"},{"kind":"text","text":"0.1"},{"kind":"text","text":"0.1"},{"kind":"text","text":"2024-02-29T10:00:00.123Z"},{"kind":"text","text":"2024-02-29"},{"kind":"text","text":"{\"k\":\"18446744073709551615\"}"},{"kind":"text","text":"[null,\"170141183460469231731687303715884105727\"]"},{"kind":"text","text":"{\"a\":1,\"b\":\"z\"}"},{"kind":"text","text":"ok"},{"kind":"text","text":"0628ec47-f46f-4904-8646-92142f864841"},{"kind":"text","text":"10.0.0.1"},{"kind":"text","text":"2001:db8::1"},{"kind":"text","text":"lc"},{"kind":"text","text":"{\"a\":{\"b\":\"18446744073709551615\"}}"},{"kind":"null","text":""},{"kind":"blob","text":"ff00"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const OPEN_DICTIONARY: &str = r#"{"grid":{"columns":["id","name"],"rows":[[{"kind":"text","text":"1"},{"kind":"text","text":"bir"}],[{"kind":"text","text":"2"},{"kind":"text","text":"iki"}],[{"kind":"text","text":"3"},{"kind":"text","text":"=1+2"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const OPEN_MV: &str = r#"{"grid":{"columns":["id","name"],"rows":[[{"kind":"text","text":"2"},{"kind":"text","text":"iki"}],[{"kind":"text","text":"18446744073709551615"},{"kind":"text","text":"bir"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const STRUCTURE_ITEMS: &str = r#"{"structure":{"relation":{"schema":"app","name":"items","kind":"table"},"columns":[{"name":"id","data_type":"UInt64","nullable":false,"primary_key":1,"identity":false,"generated":false},{"name":"name","data_type":"String","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"big","data_type":"UInt256","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"wide","data_type":"Int128","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"exact","data_type":"Decimal(38, 10)","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"price","data_type":"Decimal(10, 2)","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"ratio","data_type":"Float64","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"small","data_type":"Float32","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"at","data_type":"DateTime64(3, 'Asia/Istanbul')","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"day","data_type":"Date","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"tags","data_type":"Map(String, UInt64)","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"list","data_type":"Array(Nullable(Int128))","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"pair","data_type":"Tuple(a Int8, b String)","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"mood","data_type":"Enum8('sad' = 1, 'ok' = 2)","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"u","data_type":"UUID","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"v4","data_type":"IPv4","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"v6","data_type":"IPv6","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"label","data_type":"LowCardinality(String)","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"doc","data_type":"JSON","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"note","data_type":"Nullable(String)","nullable":true,"primary_key":0,"identity":false,"generated":false},{"name":"raw","data_type":"String","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"twice","data_type":"UInt64","nullable":false,"default":{"text":"id * 2","truncated":false},"primary_key":0,"identity":false,"generated":true,"hidden":true},{"name":"next","data_type":"UInt64","nullable":false,"default":{"text":"id + 1","truncated":false},"primary_key":0,"identity":false,"generated":true,"hidden":true}],"constraints":[],"indexes":[{"name":"PRIMARY KEY","kind":"Primary","method":"sparse","position":1,"key_part":{"text":"id","truncated":false},"details":""},{"name":"name_bloom","kind":"Index","method":"bloom_filter","position":1,"key_part":{"text":"name","truncated":false},"details":"Granularity 1"}],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"clickhouse":{"engine":"MergeTree","engine_full":{"text":"MergeTree PARTITION BY toYYYYMM(day) ORDER BY id SETTINGS index_granularity = 8192","truncated":false},"sorting_key":{"text":"id","truncated":false},"primary_key":{"text":"id","truncated":false},"partition_key":{"text":"toYYYYMM(day)","truncated":false},"codecs":[{"column":"ratio","codec":{"text":"CODEC(Gorilla(8), ZSTD(1))","truncated":false}}]}}}"#;
    pub(in super::super::super) const STRUCTURE_HEAP: &str = r#"{"structure":{"relation":{"schema":"app","name":"heap","kind":"table"},"columns":[{"name":"name","data_type":"String","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"qty","data_type":"UInt32","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"clickhouse":{"engine":"MergeTree","engine_full":{"text":"MergeTree ORDER BY tuple() SETTINGS index_granularity = 8192","truncated":false},"codecs":[]}}}"#;
    pub(in super::super::super) const STRUCTURE_MV: &str = r#"{"structure":{"relation":{"schema":"app","name":"item_mv","kind":"materialized view"},"columns":[{"name":"id","data_type":"UInt64","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"name","data_type":"String","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"definition":{"text":"SELECT id, name FROM app.items","truncated":false},"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"clickhouse":{"engine":"MaterializedView","codecs":[]}}}"#;
    pub(in super::super::super) const STRUCTURE_VIEW: &str = r#"{"structure":{"relation":{"schema":"app","name":"item_names","kind":"view"},"columns":[{"name":"id","data_type":"UInt64","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"name","data_type":"String","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"definition":{"text":"SELECT id, name FROM app.items","truncated":false},"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"clickhouse":{"engine":"View","codecs":[]}}}"#;
    pub(in super::super::super) const STRUCTURE_DICTIONARY: &str = r#"{"structure":{"relation":{"schema":"app","name":"item_dict","kind":"dictionary"},"columns":[{"name":"id","data_type":"UInt64","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"name","data_type":"String","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"clickhouse":{"engine":"Dictionary","codecs":[]}}}"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use super::captured::*;

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::ClickHouse, "reader@ch.example:8443 default").unwrap()
    }

    fn table() -> RemoteRelation {
        RemoteRelation { schema: "app".into(), name: "items".into(), kind: "table".into() }
    }

    /// The request the app builds for each operation, as its callers build it.
    fn built<'a>(operation: &'static str, endpoint: &'a Endpoint, relation: &'a RemoteRelation, browse: &'a BrowseRequest) -> Request<'a> {
        let object = match operation {
            "lookup-object" | "open-object" | "relation-structure" | "native-export-csv" => Some(relation),
            _ => None,
        };
        let mut request = Request::new(operation, endpoint, "fixture-only", Some("fixture CA"), object);
        match operation {
            "search-objects" => request.object_search = Some(ObjectSearch { query: "ite" }),
            "open-object" | "native-export-csv" => request.browse = Some(browse),
            "query" | "explain" | "native-export-jsonl" => request.sql = Some("SELECT id FROM app.items WHERE id = {{key}}"),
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
    fn clickhouse_requests_admit_exactly_the_companion_reads() {
        let endpoint = endpoint();
        assert_eq!(endpoint.port, 8443);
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
            assert_eq!(wire["source"]["engine"], "clickhouse");
            assert_eq!(wire["source"]["read_only"], true);
            assert_eq!(wire["source"]["port"], 8443);
        }
        // Views, materialized views and dictionaries open, describe and export as tables do.
        for kind in ["view", "materialized view", "dictionary"] {
            let relation = RemoteRelation { kind: kind.into(), ..table() };
            for operation in ["open-object", "relation-structure", "native-export-csv", "native-export-jsonl", "sql-catalog"] {
                let mut request = Request::new(operation, &endpoint, "fixture-only", None, Some(&relation));
                request.browse = None;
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
    fn clickhouse_refuses_every_other_request_before_the_companion_starts() {
        let endpoint = endpoint();
        let relation = table();
        let browse = BrowseRequest::default();
        // Writes, recovery, scripts, imports, transfers, migrations, comparisons, session views and relationships were
        // not verified against ClickHouse.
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
            |request: &mut Request<'_>| request.source.password = "fixture\r\nX-ClickHouse-User: default",
            |request: &mut Request<'_>| request.write_environment = Some(WriteEnvironment::Development),
            |request: &mut Request<'_>| request.schema_name = Some("app"),
            |request: &mut Request<'_>| request.sql_cursor = Some(0),
        ] as [fn(&mut Request<'_>); 10]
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
        // A dictionary is ClickHouse's alone.
        let dictionary = RemoteRelation { kind: "dictionary".into(), ..table() };
        assert!(valid_relation(Engine::ClickHouse, &dictionary));
        assert!([Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach].into_iter().all(|engine| !valid_relation(engine, &dictionary)));
    }

    #[test]
    fn real_clickhouse_replies_pass_the_app_checks() {
        let objects = parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::ClickHouse).unwrap();
        assert!(objects.relations.iter().any(|relation| relation.name == "item_dict" && relation.kind == "dictionary"));
        assert!(objects.relations.iter().any(|relation| relation.name == "item_mv" && relation.kind == "materialized view"));
        assert!(objects.relations.iter().any(|relation| relation.schema == "şema" && relation.name == "Ürün"));
        assert!(!objects.relations.iter().any(|relation| relation.schema == "system" || relation.name.starts_with(".inner")));
        assert_eq!(objects.kind_label(objects.relations.iter().find(|relation| relation.kind == "dictionary").unwrap()), "Dictionary");
        // A dictionary is ClickHouse's alone.
        assert!(parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Mysql).is_err());
        let search = parse_response::<CatalogReply>(SEARCH.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::ClickHouse).unwrap();
        assert_eq!(search.relations.len(), 4);
        let catalog = parse_response::<SqlCatalogReply>(SQL_CATALOG.as_bytes(), GRID_RESPONSE_BYTES).unwrap().sql_catalog.validate(Engine::ClickHouse).unwrap();
        let items = catalog.tables.iter().find(|table| table.name == "items").unwrap();
        assert!(items.columns.iter().any(|column| column == "twice"), "MATERIALIZED columns can be named in a query");
        assert!(catalog.tables.iter().all(|table| !table.unqualified_visible));
        // ClickHouse's plan is text rows under `explain`: the grid shows it as it is.
        let SqlOutcome::Preview(plan) = parse_response::<SqlPreviewReply>(EXPLAIN.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(true, false).unwrap()
        else {
            panic!("plan rows")
        };
        assert_eq!(plan.columns, ["explain"]);
        assert!(super::super::super::query_plan::Plan::postgres(&plan).is_none());
        assert!(super::super::super::query_plan::Plan::mysql(&plan).is_none());
        // Every typed column of `items` reads, MATERIALIZED and ALIAS columns left out; dictionaries and materialized
        // views read as tables do.
        for (reply, columns) in [
            (
                OPEN_ITEMS,
                &[
                    "id", "name", "big", "wide", "exact", "price", "ratio", "small", "at", "day", "tags", "list", "pair", "mood", "u", "v4", "v6", "label",
                    "doc", "note", "raw",
                ][..],
            ),
            (OPEN_DICTIONARY, &["id", "name"][..]),
            (OPEN_MV, &["id", "name"][..]),
        ] {
            let page = parse_response::<GridReply>(reply.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
            assert_eq!(page.columns, columns);
        }
        let SqlOutcome::Preview(rows) = parse_response::<SqlPreviewReply>(QUERY.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(false, false).unwrap()
        else {
            panic!("query rows")
        };
        assert_eq!(rows.rows.len(), 3);
    }

    #[test]
    fn real_clickhouse_issues_name_clickhouse() {
        let _english = crate::i18n::LangGuard::set("en");
        for (code, issue) in [("not_clickhouse", ReadIssue::NotClickHouse), ("unsupported_clickhouse_version", ReadIssue::UnsupportedClickHouseVersion)] {
            let reply = format!(r#"{{"native_read_issue":{{"code":"{code}"}}}}"#);
            assert_eq!(parse_response::<Verification>(reply.as_bytes(), PROBE_RESPONSE_BYTES).err(), Some(ProbeError::ReadIssue(issue)));
            assert!(issue.label().contains("ClickHouse"), "{code}");
        }
    }
}
