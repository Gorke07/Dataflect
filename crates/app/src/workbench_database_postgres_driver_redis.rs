//! The fixed native protocol surface for Redis: reads only.
//!
//! The companion reads Redis over RESP3 with code of its own (`redis.rs`), and Redis has no read-only session it could
//! ask for: only the companion's fixed read commands and its console allowlist keep it read-only, and the console runs
//! a command only when the server's own `COMMAND INFO` flags it read-only too. It admits exactly the operations below
//! (`native_redis` in the companion's `request.rs`), over a read-only, direct, password connection with verified TLS.
//! Every other request for Redis, including every write, is refused here before the companion starts, so no path the
//! companion would refuse is ever half-offered.
//!
//! Redis is not relational (`docs/design/2026-12-22-redis.md`): an object's schema is a logical database's number, its
//! name is the key's escaped text, and its kind is the key's type. Its grids are a key's value page by page, which the
//! server cannot filter, sort or search; its queries are one console command line, without parameters or plans.

use super::*;

/// The operations the companion answers for Redis.
pub(super) const OPERATIONS: [&str; 9] =
    ["verify-profile", "objects", "lookup-object", "search-objects", "open-object", "query", "relation-structure", "native-export-csv", "native-export-jsonl"];

/// The key types the companion reads, as object kinds.
pub(in crate::workbench::database_glue) const KINDS: [&str; 7] = ["string", "hash", "list", "set", "sorted set", "stream", "json"];

/// The console's allowlist, as the companion's `redis_command.rs` holds it: the command names the editor completes. The
/// companion decides what runs; this list only offers names, and a test pins it to the companion's.
pub(in crate::workbench::database_glue) const COMMANDS: [&str; 52] = [
    "DBSIZE",
    "EXISTS",
    "EXPIRETIME",
    "GET",
    "GETRANGE",
    "HEXISTS",
    "HGET",
    "HGETALL",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HSCAN",
    "HSTRLEN",
    "HVALS",
    "JSON.GET",
    "JSON.MGET",
    "JSON.TYPE",
    "LINDEX",
    "LLEN",
    "LPOS",
    "LRANGE",
    "MEMORY",
    "MGET",
    "OBJECT",
    "PEXPIRETIME",
    "PTTL",
    "SCAN",
    "SCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SSCAN",
    "STRLEN",
    "TTL",
    "TYPE",
    "XINFO",
    "XLEN",
    "XRANGE",
    "XREVRANGE",
    "ZCARD",
    "ZCOUNT",
    "ZLEXCOUNT",
    "ZMSCORE",
    "ZRANGE",
    "ZRANGEBYLEX",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREVRANGE",
    "ZREVRANGEBYSCORE",
    "ZREVRANK",
    "ZSCAN",
    "ZSCORE",
];

/// The longest search text the companion accepts.
const SEARCH_BYTES: usize = 1024;
/// The last page the companion reads of a hash, set or stream (100,000 skipped elements); lists and sorted sets are
/// read by rank, but no page beyond this is offered either.
pub(in crate::workbench::database_glue) const LAST_PAGE: usize = 2000;

/// A logical database's number, as `SELECT` takes it: decimal digits without a leading zero, within Redis's `int`.
pub(in super::super) fn valid_database(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 10
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'))
        && text.parse::<u32>().is_ok_and(|number| number <= i32::MAX as u32)
}

/// Whether `name` can be a key's object name as the companion writes it: printable text, `\` only as `\\` or a
/// lowercase `\xHH` escape. The companion checks that the name is the one canonical escape of its key, with the same
/// table of characters it escapes; the app refuses what can never be one.
pub(super) fn valid_key_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 512 || name.chars().any(char::is_control) {
        return false;
    }
    let bytes = name.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        let hex = |offset: usize| bytes.get(at + offset).is_some_and(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte));
        match bytes.get(at + 1) {
            Some(b'\\') => at += 2,
            Some(b'x') if hex(2) && hex(3) => at += 4,
            _ => return false,
        }
    }
    true
}

/// A key as an object the companion reads: a key type, a database number and a key name.
pub(super) fn valid_key(relation: &RemoteRelation) -> bool {
    KINDS.contains(&relation.kind.as_str()) && valid_database(&relation.schema) && valid_key_name(&relation.name)
}

impl BrowseRequest {
    /// The settings the companion accepts for a key: a page number and nothing else. Redis cannot filter, sort or
    /// search a value on the server, and the interface does not offer it.
    fn valid_redis(&self) -> bool {
        self.page <= LAST_PAGE && self.after().is_none() && self.time_order.is_none() && !self.has_rules()
    }
}

impl Request<'_> {
    /// Admit a Redis request only when it is one of [`OPERATIONS`] in the shape the companion answers.
    pub(super) fn validate_redis_wire(&self) -> Result<(), ProbeError> {
        let source = &self.source;
        // A read-only, direct password connection to one server and a database number: no SSH route, no client
        // certificate, nothing to write with.
        if source.engine != "redis"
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
            || !valid_database(source.database)
            || source.user.is_empty()
            || source.ca_certificate_pem.is_some_and(|ca| ca.trim().is_empty() || ca.len() > MAX_CA_BYTES)
        {
            return Err(ProbeError::Rejected);
        }
        // No write, script, comparison, import, transfer, migration or edit input, no parameters and no editor cursor:
        // the app sends the one command line it read itself.
        if !OPERATIONS.contains(&self.operation)
            || self.parameters.is_some()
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
        if self.sql.is_some() && !(self.operation == "query" || export) {
            return Err(ProbeError::Rejected);
        }
        let line = self.sql.is_some_and(|line| line.len() <= MAX_SQL_BYTES && !line.trim().is_empty() && !line.contains('\0'));
        let allowed = match self.operation {
            "verify-profile" | "objects" => self.object.is_none() && self.browse.is_none(),
            "search-objects" => {
                self.object.is_none()
                    && self.browse.is_none()
                    && self
                        .object_search
                        .as_ref()
                        .is_some_and(|search| !search.query.is_empty() && search.query.len() <= SEARCH_BYTES && !search.query.contains('\0'))
            }
            "lookup-object" => {
                self.object.is_some_and(|key| key.kind.is_empty() && valid_database(&key.schema) && valid_key_name(&key.name)) && self.browse.is_none()
            }
            "open-object" => self.object.is_some_and(valid_key) && self.browse.is_none_or(BrowseRequest::valid_redis),
            "relation-structure" => self.object.is_some_and(valid_key) && self.browse.is_none(),
            "query" => self.object.is_none() && self.browse.is_none() && line,
            _ if self.sql.is_some() => self.object.is_none() && self.browse.is_none() && line,
            // An export of a key starts at its first element.
            _ => self.object.is_some_and(valid_key) && self.browse.is_none_or(|browse| browse.page == 0 && browse.valid_redis()),
        };
        if allowed { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// Replies of the real companion against Redis 8.12.2 (the `redis:8` image), captured from a fixture like the one of
/// `crates/driver/tests/live_redis.rs` and kept unedited, so the app's checks are tested against what it really
/// receives.
#[cfg(test)]
pub(in super::super::super) mod captured {
    pub(in super::super::super) const OBJECTS: &str = r#"{"objects":[{"schema":"0","name":"bin:\\\\xff","kind":"string"},{"schema":"0","name":"greeting","kind":"string"},{"schema":"0","name":"queue","kind":"list"},{"schema":"0","name":"scores","kind":"sorted set"},{"schema":"0","name":"user:1","kind":"hash"},{"schema":"3","name":"other","kind":"string"}]}"#;
    pub(in super::super::super) const SEARCH: &str = r#"{"objects":[{"schema":"0","name":"user:1","kind":"hash"}]}"#;
    pub(in super::super::super) const OPEN_HASH: &str = r#"{"grid":{"columns":["field","value"],"rows":[[{"kind":"text","text":"name"},{"kind":"text","text":"Ada"}],[{"kind":"text","text":"lang"},{"kind":"text","text":"şema"}]],"more_rows":false,"hidden_columns":0}}"#;
    pub(in super::super::super) const STRUCTURE_HASH: &str = r#"{"structure":{"relation":{"schema":"0","name":"user:1","kind":"hash"},"columns":[{"name":"field","data_type":"bytes","nullable":false,"primary_key":0,"identity":false,"generated":false},{"name":"value","data_type":"bytes","nullable":false,"primary_key":0,"identity":false,"generated":false}],"constraints":[],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,"redis":{"type":"hash","encoding":"listpack","memory_bytes":56,"length":2}}}"#;
    pub(in super::super::super) const QUERY_HASH: &str = r#"{"grid":{"columns":["key","value"],"rows":[[{"kind":"text","text":"name"},{"kind":"text","text":"Ada"}],[{"kind":"text","text":"lang"},{"kind":"text","text":"şema"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":0}"#;
    pub(in super::super::super) const QUERY_ZSET: &str = r#"{"grid":{"columns":["index","value"],"rows":[[{"kind":"text","text":"0"},{"kind":"text","text":"[\"b\", 0.1]"}],[{"kind":"text","text":"1"},{"kind":"text","text":"[\"a\", 1.5]"}]],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":0}"#;
    pub(in super::super::super) const REFUSED: &str = r#"{"native_read_issue":{"code":"redis_command_refused"}}"#;
    pub(in super::super::super) const SYNTAX: &str = r#"{"native_read_issue":{"code":"syntax_error"}}"#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::Redis, "reader@cache.example 0").unwrap()
    }

    fn hash() -> RemoteRelation {
        RemoteRelation { schema: "0".into(), name: "user:1".into(), kind: "hash".into() }
    }

    /// The request the app builds for each operation, as its callers build it.
    fn built<'a>(operation: &'static str, endpoint: &'a Endpoint, relation: &'a RemoteRelation, browse: &'a BrowseRequest) -> Request<'a> {
        let object = match operation {
            "lookup-object" | "open-object" | "relation-structure" | "native-export-csv" => Some(relation),
            _ => None,
        };
        let mut request = Request::new(operation, endpoint, "fixture-only", Some("fixture CA"), object);
        match operation {
            "search-objects" => request.object_search = Some(ObjectSearch { query: "user" }),
            "open-object" | "native-export-csv" => request.browse = Some(browse),
            "query" | "native-export-jsonl" => request.sql = Some("HGETALL user:1"),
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
    fn redis_requests_admit_exactly_the_companion_reads() {
        let endpoint = endpoint();
        assert_eq!(endpoint.port, 6379);
        let lookup = RemoteRelation { kind: String::new(), ..hash() };
        let relation = hash();
        let browse = BrowseRequest { page: 3, ..BrowseRequest::default() };
        let first = BrowseRequest::default();
        for operation in OPERATIONS {
            let relation = if operation == "lookup-object" { &lookup } else { &relation };
            let browse = if operation == "native-export-csv" { &first } else { &browse };
            let request = built(operation, &endpoint, relation, browse);
            let mut written = Vec::new();
            send_request(&mut written, &request).unwrap_or_else(|error| panic!("{operation}: {error:?}"));
            let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(wire["operation"], operation);
            assert_eq!(wire["source"]["engine"], "redis");
            assert_eq!(wire["source"]["read_only"], true);
            assert_eq!(wire["source"]["port"], 6379);
            assert_eq!(wire["source"]["database"], "0");
        }
        // Every key type opens, describes and exports; a binary key travels as its escaped name.
        for kind in KINDS {
            let relation = RemoteRelation { schema: "15".into(), name: "bin:\\xff\\x00".into(), kind: kind.into() };
            for operation in ["open-object", "relation-structure", "native-export-csv", "native-export-jsonl"] {
                let mut request = Request::new(operation, &endpoint, "fixture-only", None, Some(&relation));
                request.browse = None;
                assert_eq!(request.validate_wire(), Ok(()), "{operation} {kind}");
            }
        }
        // Another database number is a profile's database too.
        let other = Endpoint::parse_for(Engine::Redis, "reader@cache.example:6380 15").unwrap();
        assert_eq!(built("verify-profile", &other, &relation, &browse).validate_wire(), Ok(()));
        let last = BrowseRequest { page: LAST_PAGE, ..BrowseRequest::default() };
        assert_eq!(built("open-object", &endpoint, &relation, &last).validate_wire(), Ok(()));
    }

    #[test]
    fn redis_refuses_every_other_request_before_the_companion_starts() {
        let endpoint = endpoint();
        let relation = hash();
        let browse = BrowseRequest::default();
        // Plans, completion catalogs, relationships, writes, recovery, scripts, imports, transfers, migrations,
        // comparisons and session views were not built for Redis.
        for operation in [
            "explain",
            "sql-catalog",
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
            |request: &mut Request<'_>| request.source.database = "app",
            |request: &mut Request<'_>| request.source.database = "01",
            |request: &mut Request<'_>| request.source.database = "2147483648",
            |request: &mut Request<'_>| request.write_environment = Some(WriteEnvironment::Development),
            |request: &mut Request<'_>| request.schema_name = Some("0"),
            |request: &mut Request<'_>| request.sql_cursor = Some(0),
        ] as [fn(&mut Request<'_>); 12]
        {
            for operation in ["verify-profile", "query"] {
                let mut request = built(operation, &endpoint, &relation, &browse);
                mutate(&mut request);
                blocked(request);
            }
        }
        // A command line has no parameters, and is never empty.
        let values = BTreeMap::from([("key".into(), SqlParameter::Integer(1))]);
        let mut query = built("query", &endpoint, &relation, &browse);
        query.parameters = Some(wire_parameters(&values).unwrap());
        blocked(query);
        for line in [None, Some("   "), Some("GET \0")] {
            let mut query = built("query", &endpoint, &relation, &browse);
            query.sql = line;
            blocked(query);
        }
        // A key's value is read page by page, without filters, sorts or a search, and only so far.
        for rules in [
            BrowseRequest { filters: vec![BrowseFilter { column: "field".into(), value: "f1".into() }], ..BrowseRequest::default() },
            BrowseRequest { sorts: vec![BrowseSort { column: "value".into(), descending: true }], ..BrowseRequest::default() },
            BrowseRequest { search: Some("x".into()), ..BrowseRequest::default() },
            BrowseRequest { page: LAST_PAGE + 1, ..BrowseRequest::default() },
        ] {
            blocked(built("open-object", &endpoint, &relation, &rules));
        }
        let paged = BrowseRequest { page: 2, ..BrowseRequest::default() };
        blocked(built("native-export-csv", &endpoint, &relation, &paged));
        let mut structure = built("relation-structure", &endpoint, &relation, &browse);
        structure.browse = Some(&browse);
        blocked(structure);
        let mut objects = built("objects", &endpoint, &relation, &browse);
        objects.sql = Some("DBSIZE");
        blocked(objects);
        // Only Redis key types, database numbers and canonical key names; and those are Redis's alone.
        for key in [
            RemoteRelation { kind: "table".into(), ..hash() },
            RemoteRelation { schema: "public".into(), ..hash() },
            RemoteRelation { name: "\\xFF".into(), ..hash() },
            RemoteRelation { name: "trailing\\".into(), ..hash() },
            RemoteRelation { name: "tab\there".into(), ..hash() },
            RemoteRelation { name: String::new(), ..hash() },
        ] {
            blocked(Request::new("open-object", &endpoint, "fixture-only", None, Some(&key)));
        }
        assert!(valid_relation(Engine::Redis, &hash()));
        assert!(!valid_relation(Engine::Redis, &RemoteRelation { kind: "table".into(), ..hash() }));
        assert!(
            [Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach, Engine::ClickHouse]
                .into_iter()
                .all(|engine| !valid_relation(engine, &hash()))
        );
    }

    /// The engine is read-only everywhere the app asks: no full workspace, recovery, relationships, local file, SSH
    /// route or client certificate; its wire name, label and port are Redis's.
    #[test]
    fn redis_engine_is_wired_read_only() {
        let engine = Engine::Redis;
        assert_eq!((engine.label(), engine.port()), ("Redis", 6379));
        assert_eq!(serde_json::to_value(engine).unwrap(), "redis");
        assert_eq!(serde_json::from_value::<Engine>("redis".into()).unwrap(), engine);
        assert!(engine.recovery_engine().is_none());
        assert!(!engine.supports_full_workspace() && !engine.has_relationships() && !engine.is_local_file());
        assert!(engine.is_key_value());
        assert!(
            [Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach, Engine::ClickHouse, Engine::DuckDb]
                .into_iter()
                .all(|other| !other.is_key_value())
        );
        assert!(!super::super::supports_schema_snapshot(engine));
        let endpoint = Endpoint::parse_for(engine, "reader@cache.example 3").unwrap();
        assert_eq!((endpoint.port, endpoint.database.as_str(), endpoint.user.as_str()), (6379, "3", "reader"));
        // A logical database is a number, and no SSH route or client certificate reaches Redis.
        assert!(Endpoint::parse_for(engine, "reader@cache.example app").is_none());
        assert!(endpoint.clone().with_ssh_bastion(Some("edge")).is_none());
    }

    #[test]
    fn database_numbers_and_key_names_follow_the_companion() {
        for text in ["0", "15", "2147483647"] {
            assert!(valid_database(text), "{text}");
        }
        for text in ["", "00", "01", "-1", "+1", "2147483648", "1 ", "a"] {
            assert!(!valid_database(text), "{text:?}");
        }
        for name in ["user:1", "back\\\\slash", "bin:\\xff\\x00", "şema:ürün", "a b"] {
            assert!(valid_key_name(name), "{name}");
        }
        for name in ["", "\\", "\\x4", "\\xFF", "\\q", "line\nbreak"] {
            assert!(!valid_key_name(name), "{name:?}");
        }
        assert!(!valid_key_name(&"a".repeat(513)));
    }

    #[test]
    fn real_redis_replies_pass_the_app_checks() {
        use super::captured::*;
        let objects = parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Redis).unwrap();
        assert_eq!(objects.relations.len(), 6);
        assert!(objects.relations.iter().any(|key| key.schema == "3" && key.name == "other"));
        let zset = objects.relations.iter().find(|key| key.kind == "sorted set").unwrap();
        let _english = crate::i18n::LangGuard::set("en");
        assert_eq!(objects.kind_label(zset), "Sorted set");
        // Keys are Redis's alone; another engine's catalog check refuses them.
        assert!(parse_response::<CatalogReply>(OBJECTS.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Mysql).is_err());
        // A Redis list may say it is incomplete with fewer objects than the limit; other engines may not.
        let partial = r#"{"objects":[{"schema":"0","name":"user:1","kind":"hash"}],"more_objects":true}"#;
        assert!(parse_response::<CatalogReply>(partial.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Redis).unwrap().more);
        let table = partial.replace("\"hash\"", "\"table\"");
        assert!(parse_response::<CatalogReply>(table.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().into_catalog(Engine::Postgres).is_err());
        let search = parse_response::<CatalogReply>(SEARCH.as_bytes(), CATALOG_RESPONSE_BYTES).unwrap().with_limit(Engine::Redis, 100).unwrap();
        assert_eq!(search.relations.len(), 1);
        let page = parse_response::<GridReply>(OPEN_HASH.as_bytes(), GRID_RESPONSE_BYTES).unwrap().grid.into_preview(PAGE_ROWS, false).unwrap();
        assert_eq!(page.columns, ["field", "value"]);
        assert_eq!(page.rows.len(), 2);
        for (reply, columns) in [(QUERY_HASH, &["key", "value"]), (QUERY_ZSET, &["index", "value"])] {
            let SqlOutcome::Preview(rows) =
                parse_response::<SqlPreviewReply>(reply.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_outcome(false, false).unwrap()
            else {
                panic!("console rows")
            };
            assert_eq!(rows.columns, columns);
            assert_eq!(rows.rows.len(), 2);
        }
    }

    #[test]
    fn real_redis_issues_name_redis() {
        use super::captured::{REFUSED, SYNTAX};
        let _english = crate::i18n::LangGuard::set("en");
        for (code, issue) in [("not_redis", ReadIssue::NotRedis), ("unsupported_redis_server", ReadIssue::UnsupportedRedisServer)] {
            let reply = format!(r#"{{"native_read_issue":{{"code":"{code}"}}}}"#);
            assert_eq!(parse_response::<Verification>(reply.as_bytes(), PROBE_RESPONSE_BYTES).err(), Some(ProbeError::ReadIssue(issue)));
            assert!(issue.label().contains("Redis"), "{code}");
        }
        assert_eq!(
            parse_response::<SqlPreviewReply>(REFUSED.as_bytes(), GRID_RESPONSE_BYTES).err(),
            Some(ProbeError::ReadIssue(ReadIssue::RedisCommandRefused))
        );
        assert_eq!(parse_response::<SqlPreviewReply>(SYNTAX.as_bytes(), GRID_RESPONSE_BYTES).err(), Some(ProbeError::ReadIssue(ReadIssue::SyntaxError)));
        // The companion never sends the Redis wording of a syntax error: `run_reporting` names it.
        assert!(parse_response::<Verification>(br#"{"native_read_issue":{"code":"redis_command_syntax"}}"#, PROBE_RESPONSE_BYTES).is_err());
        assert!(!ReadIssue::RedisCommandSyntax.label().contains("SQL"));
    }

    /// The editor completes exactly the companion's allowlist.
    #[test]
    fn completion_names_are_the_companion_allowlist() {
        let source = include_str!("../../driver/src/redis_command.rs");
        let start = source.find("const ALLOWED").expect("the companion's allowlist");
        let list = &source[start..start + source[start..].find("];").unwrap()];
        // Each entry is `("NAME", None)` or `("NAME", Some("SUBCOMMAND"))`: the editor completes the name.
        let mut names: Vec<String> = list.lines().filter_map(|line| line.trim().strip_prefix("(\"")?.split('"').next().map(str::to_owned)).collect();
        names.sort();
        names.dedup();
        let mut ours: Vec<String> = COMMANDS.iter().map(|name| (*name).to_owned()).collect();
        ours.sort();
        assert_eq!(ours, names);
    }
}
