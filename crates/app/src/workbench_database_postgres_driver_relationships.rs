//! Validate the companion's scoped foreign-key receipt before rendering it.

use std::collections::BTreeSet;

use database::QueryCancellation;
use serde::Deserialize;

use super::super::super::schema_view::relationships::{Edge, Graph, Node};
use super::{Endpoint, Engine, ProbeError, RemoteRelation, Request, run, schema::SchemaForeignKey, valid_identifier_for_engine, valid_relation};

const RESPONSE_BYTES: u64 = 256 * 1024 + 64;
const MAX_MAPPINGS: usize = 1_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    snapshot: Snapshot,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    engine: Engine,
    tables: Vec<Table>,
    #[serde(default)]
    relationships_limited: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    object: RemoteRelation,
    columns: Vec<serde_json::Value>,
    facets: std::collections::BTreeMap<String, serde_json::Value>,
    foreign_keys: Vec<SchemaForeignKey>,
}

pub(in super::super) fn relationships(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    cancellation: &QueryCancellation,
) -> Result<Graph, ProbeError> {
    if !endpoint.engine.has_relationships() || !valid_relation(endpoint.engine, relation) || endpoint.engine == Engine::SqlServer && relation.kind != "table" {
        return Err(ProbeError::Rejected);
    }
    let reply: Reply = run(Request::new("object-relationships", &endpoint, &password, ca, Some(relation)), cancellation, RESPONSE_BYTES)?;
    reply.snapshot.graph(endpoint.engine, relation).ok_or(ProbeError::InvalidResponse)
}

impl Snapshot {
    fn graph(self, engine: Engine, focal: &RemoteRelation) -> Option<Graph> {
        let sql_server = engine == Engine::SqlServer;
        if self.engine != engine || self.tables.is_empty() || self.tables.len() > MAX_MAPPINGS + 1 || sql_server && focal.kind != "table" {
            return None;
        }
        let tables = self
            .tables
            .iter()
            .map(|table| ((table.object.schema.as_str(), table.object.name.as_str()), &table.object))
            .collect::<std::collections::BTreeMap<_, _>>();
        if tables.len() != self.tables.len() || tables.get(&(focal.schema.as_str(), focal.name.as_str())).copied() != Some(focal) {
            return None;
        }
        let mut graph = Graph::new(node(focal), self.relationships_limited);
        let mut mappings_total = 0;
        let mut incident = BTreeSet::from([(focal.schema.as_str(), focal.name.as_str())]);
        for table in &self.tables {
            if !table.columns.is_empty() || !table.facets.is_empty() || !valid_relation(engine, &table.object) || sql_server && table.object.kind != "table" {
                return None;
            }
            let mut names = BTreeSet::new();
            for key in &table.foreign_keys {
                let related = tables.get(&(key.target_schema.as_str(), key.target_name.as_str())).copied()?;
                mappings_total += key.columns.len();
                if mappings_total > MAX_MAPPINGS
                    || table.object.kind != "table"
                    || related.kind != "table"
                    || (&table.object != focal && related != focal)
                    || (engine == Engine::Mysql && (related.schema != focal.schema || table.object.schema != focal.schema))
                    || !valid_identifier_for_engine(engine, &key.name)
                    || !names.insert(&key.name)
                    || !valid_action(&key.on_update)
                    || !valid_action(&key.on_delete)
                    || !matches!(key.match_type.as_str(), "NONE" | "SIMPLE" | "FULL" | "PARTIAL")
                    || sql_server && (key.match_type != "NONE" || key.on_update == "RESTRICT" || key.on_delete == "RESTRICT")
                    || key.columns.is_empty()
                {
                    return None;
                }
                if sql_server {
                    incident.insert((table.object.schema.as_str(), table.object.name.as_str()));
                    incident.insert((related.schema.as_str(), related.name.as_str()));
                }
                let mut from_columns = BTreeSet::new();
                let mut to_columns = BTreeSet::new();
                if !key.columns.iter().all(|pair| {
                    valid_identifier_for_engine(engine, &pair.from)
                        && from_columns.insert(pair.from.as_str())
                        && pair.to.as_deref().is_some_and(|column| valid_identifier_for_engine(engine, column) && (!sql_server || to_columns.insert(column)))
                }) {
                    return None;
                }
                graph.add(Edge {
                    name: Some(key.name.clone()),
                    from: node(&table.object),
                    to: node(related),
                    target_visible: true,
                    columns: key.columns.iter().map(|pair| (pair.from.clone(), pair.to.clone())).collect(),
                    on_update: key.on_update.clone(),
                    on_delete: key.on_delete.clone(),
                });
            }
        }
        (!sql_server || incident.len() == tables.len()).then_some(graph)
    }
}

fn node(relation: &RemoteRelation) -> Node {
    Node { schema: relation.schema.clone(), name: relation.name.clone() }
}

fn valid_action(action: &str) -> bool {
    matches!(action, "NO ACTION" | "RESTRICT" | "CASCADE" | "SET NULL" | "SET DEFAULT")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn table(schema: &str, table: &str, keys: Vec<Value>) -> Value {
        json!({
            "object":{"schema":schema,"name":table,"kind":"table"},
            "columns":[],"facets":{},"foreign_keys":keys
        })
    }

    fn key(name: &str, target: &str) -> Value {
        json!({
            "name":name,"target_schema":"S","target_name":target,
            "columns":[{"from":"a key","to":"A"},{"from":"\"second","to":"B"}],
            "on_update":"CASCADE","on_delete":"NO ACTION","match":"NONE"
        })
    }

    /// A reply of the real companion against CockroachDB v25.4.
    #[test]
    fn real_cockroach_relationships_pass_the_app_checks() {
        let snapshot = serde_json::from_str::<Reply>(super::super::cockroach::captured::RELATIONSHIPS_ORDERS).unwrap().snapshot;
        let focal = RemoteRelation { schema: "public".into(), name: "orders".into(), kind: "table".into() };
        let graph = snapshot.graph(Engine::Cockroach, &focal).unwrap();
        assert_eq!(graph.edges().len(), 1);
        assert_eq!(graph.edges()[0].name.as_deref(), Some("orders_item_id_fkey"));
        let snapshot = serde_json::from_str::<Reply>(super::super::cockroach::captured::RELATIONSHIPS_ORDERS).unwrap().snapshot;
        assert!(snapshot.graph(Engine::Postgres, &focal).is_none(), "a CockroachDB reply never answers a PostgreSQL request");
    }

    /// ClickHouse has no foreign keys: the app never asks for them, before the companion starts.
    #[test]
    fn clickhouse_has_no_relationships_to_ask_for() {
        let endpoint = Endpoint::parse_for(Engine::ClickHouse, "reader@ch.example default").unwrap();
        let relation = RemoteRelation { schema: "app".into(), name: "items".into(), kind: "table".into() };
        let refused = relationships(endpoint, "fixture-only".into(), None, &relation, &QueryCancellation::default());
        assert_eq!(refused.err(), Some(ProbeError::Rejected));
        assert!(!Engine::ClickHouse.has_relationships());
        assert!([Engine::Postgres, Engine::Mysql, Engine::SqlServer, Engine::Cockroach].into_iter().all(Engine::has_relationships));
    }

    /// The companion does not read DuckDB's foreign keys: the app never asks for them, before the companion starts.
    #[test]
    fn duckdb_has_no_relationships_to_ask_for() {
        let endpoint = Endpoint::duckdb(std::path::Path::new("/data/shop.duckdb")).unwrap();
        let relation = RemoteRelation { schema: "main".into(), name: "orders".into(), kind: "table".into() };
        let refused = relationships(endpoint, String::new(), None, &relation, &QueryCancellation::default());
        assert_eq!(refused.err(), Some(ProbeError::Rejected));
        assert!(!Engine::DuckDb.has_relationships());
    }

    /// Redis keys reference nothing: the app never asks for relationships, before the companion starts.
    #[test]
    fn redis_has_no_relationships_to_ask_for() {
        let endpoint = Endpoint::parse_for(Engine::Redis, "reader@cache.example 0").unwrap();
        let relation = RemoteRelation { schema: "0".into(), name: "user:1".into(), kind: "hash".into() };
        let refused = relationships(endpoint, "secret".into(), None, &relation, &QueryCancellation::default());
        assert_eq!(refused.err(), Some(ProbeError::Rejected));
        assert!(!Engine::Redis.has_relationships());
    }

    /// MongoDB documents declare no references between collections: the app never asks, before the companion starts.
    #[test]
    fn mongodb_has_no_relationships_to_ask_for() {
        let endpoint = Endpoint::parse_for(Engine::MongoDb, "reader@db.example admin").unwrap();
        let relation = RemoteRelation { schema: "shop".into(), name: "orders".into(), kind: "collection".into() };
        let refused = relationships(endpoint, "secret".into(), None, &relation, &QueryCancellation::default());
        assert_eq!(refused.err(), Some(ProbeError::Rejected));
        assert!(!Engine::MongoDb.has_relationships());
    }

    #[test]
    fn er_receipt_preserves_exact_composite_edges_and_reports_limits() {
        let focal = RemoteRelation { schema: "S".into(), name: "focal".into(), kind: "table".into() };
        let peer = "other.\"name";
        let value = json!({
            "engine":"mysql","relationships_limited":true,"tables":[
                table("S","focal",vec![key("self","focal")]),
                table("S",peer,vec![key("inbound","focal")])
            ]
        });
        let snapshot = serde_json::from_value::<Snapshot>(value.clone()).unwrap();
        let graph = snapshot.graph(Engine::Mysql, &focal).unwrap();
        assert!(graph.limited());
        assert_eq!(graph.edges().len(), 2);
        assert_eq!(graph.edges()[0].from, graph.edges()[0].to);
        assert_eq!(graph.edges()[1].from.name, peer);
        assert_eq!(graph.edges()[1].columns[1], ("\"second".into(), Some("B".into())));

        let mut missing_peer = value.clone();
        missing_peer["tables"][0]["foreign_keys"][0]["target_name"] = json!("hidden");
        assert!(serde_json::from_value::<Snapshot>(missing_peer).unwrap().graph(Engine::Mysql, &focal).is_none());
        let mut unrelated = value;
        unrelated["tables"][1]["foreign_keys"][0]["target_name"] = json!(peer);
        assert!(serde_json::from_value::<Snapshot>(unrelated).unwrap().graph(Engine::Mysql, &focal).is_none());
    }

    #[test]
    fn sql_server_er_receipt_validates_incident_edges_and_utf16_identifiers() {
        let focal = RemoteRelation { schema: "S".into(), name: "focal".into(), kind: "table".into() };
        let long_allowed = "𐐀".repeat(64);
        let mut inbound = key("FK_𐐀", "focal");
        inbound["columns"][0]["from"] = json!(&long_allowed);
        let value = json!({
            "engine":"sqlserver", "relationships_limited":true, "tables":[
                table("S","focal",vec![key("FK_self","focal")]),
                table("other schema","table]name",vec![inbound])
            ]
        });
        let parse = |value| serde_json::from_value::<Snapshot>(value).unwrap().graph(Engine::SqlServer, &focal);
        let graph = parse(value.clone()).unwrap();
        assert!(graph.limited());
        assert_eq!(graph.edges().len(), 2);
        assert_eq!(graph.edges()[0].from, graph.edges()[0].to);
        assert_eq!(graph.edges()[1].from.schema, "other schema");
        assert_eq!(graph.edges()[1].columns[0].0, long_allowed);

        for pointer in ["/tables/1/foreign_keys/0/name", "/tables/1/foreign_keys/0/columns/0/from", "/tables/1/foreign_keys/0/columns/0/to"] {
            let mut too_long = value.clone();
            *too_long.pointer_mut(pointer).unwrap() = json!("𐐀".repeat(65));
            assert!(parse(too_long).is_none(), "accepted an oversized identifier at {pointer}");
        }
        let mut duplicate_target = value.clone();
        duplicate_target["tables"][1]["foreign_keys"][0]["columns"][1]["to"] = json!("A");
        assert!(parse(duplicate_target).is_none());
        let mut unrelated = value;
        unrelated["tables"].as_array_mut().unwrap().push(table("other schema", "unrelated", Vec::new()));
        assert!(parse(unrelated).is_none());
    }
}
