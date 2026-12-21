//! Validated, read-only schema metadata from the native database companion.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use database::QueryCancellation;
use serde::{Deserialize, Serialize};

use super::{Endpoint, Engine, ProbeError, RemoteRelation, Request, run, valid_identifier, valid_relation};

const RESPONSE_BYTES: u64 = 2 * 1024 * 1024 + 64;
const MAX_SCHEMAS: usize = 1_000;
const MAX_OBJECTS: usize = 1_000;
const MAX_RECORDS: usize = 25_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct SchemaSnapshot {
    pub(in super::super) engine: Engine,
    pub(in super::super) schema_name: String,
    pub(in super::super) scope_complete: bool,
    namespaces: Vec<String>,
    pub(in super::super) tables: Vec<SchemaTable>,
    #[serde(default)]
    pub(in super::super) relationships_limited: bool,
    #[serde(default)]
    pub(in super::super) migration_relation_names: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct SchemaTable {
    pub(in super::super) object: RemoteRelation,
    pub(in super::super) columns: Vec<SchemaColumn>,
    pub(in super::super) foreign_keys: Vec<SchemaForeignKey>,
    // Keep duplicate facet keys detectable; a plain map silently overwrites them.
    #[serde(deserialize_with = "read_facets")]
    pub(in super::super) facets: BTreeMap<String, String>,
    #[serde(default)]
    pub(in super::super) limitations: Vec<Limitation>,
    #[serde(default)]
    pub(in super::super) migration_append: Option<AppendProof>,
    #[serde(default)]
    pub(in super::super) migration_indexes: Option<IndexProof>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AppendProof {
    pub(in super::super) structure: String,
    pub(in super::super) columns: Vec<AppendColumn>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct AppendColumn {
    pub(in super::super) name: String,
    pub(in super::super) declaration: String,
    #[serde(default)]
    pub(in super::super) add_type: Option<AppendType>,
    #[serde(default, deserialize_with = "read_optional_string")]
    pub(in super::super) add_default: Option<String>,
    #[serde(default, deserialize_with = "read_optional_string")]
    pub(in super::super) add_default_constraint: Option<String>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct IndexProof {
    pub(in super::super) structure: String,
    pub(in super::super) indexes: Vec<SimpleIndex>,
    #[serde(default, deserialize_with = "read_index_definitions")]
    pub(in super::super) definitions: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct SimpleIndex {
    pub(in super::super) name: String,
    pub(in super::super) columns: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum AppendType {
    PgBoolean,
    PgSmallint,
    PgInteger,
    PgBigint,
    PgReal,
    PgDoublePrecision,
    PgBytea,
    PgDate,
    PgUuid,
    PgJson,
    PgJsonb,
    PgNumeric,
    PgTimestamp,
    PgTimestamptz,
    MysqlTinyint,
    MysqlSmallint,
    MysqlMediumint,
    MysqlInteger,
    MysqlBigint,
    MysqlDate,
    MysqlDecimal,
    MysqlDatetime,
    MysqlTimestamp,
    SqlserverTinyint,
    SqlserverSmallint,
    SqlserverInt,
    SqlserverBigint,
    SqlserverBit,
    SqlserverFloat,
    SqlserverReal,
    SqlserverMoney,
    SqlserverSmallmoney,
    SqlserverDate,
    SqlserverDatetime,
    SqlserverSmalldatetime,
    SqlserverUniqueidentifier,
    SqlserverDecimal,
    SqlserverNumeric,
    SqlserverTime,
    SqlserverDatetime2,
    SqlserverDatetimeoffset,
    SqlserverVarchar,
    SqlserverNvarchar,
    SqlserverChar,
    SqlserverNchar,
    SqlserverVarbinary,
    SqlserverBinary,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum Limitation {
    Columns,
    ForeignKeys,
    Definitions,
    Triggers,
    Indexes,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct SchemaColumn {
    pub(in super::super) name: String,
    #[serde(rename = "type")]
    pub(in super::super) data_type: String,
    pub(in super::super) nullable: bool,
    pub(in super::super) default: Option<String>,
    pub(in super::super) primary_key: usize,
    pub(in super::super) options: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct SchemaForeignKey {
    pub(in super::super) name: String,
    pub(in super::super) target_schema: String,
    pub(in super::super) target_name: String,
    pub(in super::super) columns: Vec<ColumnPair>,
    pub(in super::super) on_update: String,
    pub(in super::super) on_delete: String,
    #[serde(rename = "match")]
    pub(in super::super) match_type: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ColumnPair {
    pub(in super::super) from: String,
    pub(in super::super) to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamesReply {
    schema_names: Vec<String>,
}

pub(in super::super) fn schema_names(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    cancellation: &QueryCancellation,
) -> Result<Vec<String>, ProbeError> {
    let reply: NamesReply = run(Request::new("native-schema-names", &endpoint, &password, ca, None), cancellation, RESPONSE_BYTES)?;
    if valid_names(&reply.schema_names)
        && (endpoint.engine != Engine::Mysql || reply.schema_names.len() <= 1)
        && (endpoint.engine != Engine::SqlServer || reply.schema_names.iter().all(|name| super::valid_sql_server_identifier(name)))
    {
        Ok(reply.schema_names)
    } else {
        Err(ProbeError::InvalidResponse)
    }
}

/// Engines whose driver takes a schema snapshot: every full workspace, and SQL Server, read-only.
pub(in super::super) fn supports_schema_snapshot(engine: Engine) -> bool {
    engine.supports_full_workspace() || engine == Engine::SqlServer
}

pub(in super::super) fn schema_snapshot(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    schema: &str,
    cancellation: &QueryCancellation,
) -> Result<SchemaSnapshot, ProbeError> {
    if !supports_schema_snapshot(endpoint.engine) || !valid_identifier(schema) {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new("native-schema-snapshot", &endpoint, &password, ca, None);
    request.schema_name = Some(schema);
    let reply: SnapshotReply = run(request, cancellation, RESPONSE_BYTES)?;
    let snapshot = reply.snapshot;
    if snapshot.valid_for(endpoint.engine, schema) { Ok(snapshot) } else { Err(ProbeError::InvalidResponse) }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotReply {
    snapshot: SchemaSnapshot,
}

impl SchemaSnapshot {
    pub(in super::super) fn is_complete(&self) -> bool {
        self.scope_complete && !self.relationships_limited && self.tables.iter().all(SchemaTable::is_complete)
    }

    fn valid_for(&self, engine: Engine, schema: &str) -> bool {
        if !supports_schema_snapshot(engine)
            || self.engine != engine
            || self.schema_name != schema
            || !valid_names(&self.namespaces)
            || !self.namespaces.iter().any(|name| name == schema)
            || (engine == Engine::Mysql && self.namespaces.len() != 1)
            || self.tables.len() > MAX_OBJECTS
        {
            return false;
        }
        let mut names = BTreeSet::new();
        let mut records = 0;
        let mut relation_claims = BTreeSet::new();
        let inventory = self.migration_relation_names.as_deref();
        if inventory.is_some_and(|names| {
            engine != Engine::Postgres
                || !self.scope_complete
                || names.len() > MAX_RECORDS
                || !names.iter().all(|name| valid_identifier(name))
                || !names.windows(2).all(|pair| pair[0] < pair[1])
        }) {
            return false;
        }
        let mut index_records = inventory.map_or(0, <[String]>::len);
        self.tables.iter().all(|table| {
            records += table.columns.len() + table.facets.len() + table.foreign_keys.iter().map(|key| key.columns.len().max(1)).sum::<usize>();
            if let Some(proof) = &table.migration_indexes {
                index_records += proof.indexes.iter().map(|index| 1 + index.columns.len()).sum::<usize>();
                index_records += proof.definitions.as_ref().map_or(0, BTreeMap::len);
                if !self.scope_complete || engine == Engine::Postgres && inventory.is_none() || index_records > MAX_RECORDS {
                    return false;
                }
            }
            let claims_valid = inventory.is_none_or(|names| {
                std::iter::once(table.object.name.as_str())
                    .chain(table.facets.keys().filter_map(|facet| facet.strip_prefix("index ")))
                    .all(|name| names.binary_search_by(|candidate| candidate.as_str().cmp(name)).is_ok() && relation_claims.insert(name))
            });
            records <= MAX_RECORDS && claims_valid && names.insert(&table.object.name) && table.valid_for(engine, schema)
        })
    }
}

impl SchemaTable {
    pub(in super::super) fn is_complete(&self) -> bool {
        self.limitations.is_empty()
            && self.facets.get("object definition").is_some_and(|hash| !hash.is_empty())
            && self.facets.values().all(|hash| !hash.is_empty())
    }

    fn valid_for(&self, engine: Engine, schema: &str) -> bool {
        if self.object.schema != schema
            || !valid_relation(engine, &self.object)
            || self.limitations.iter().copied().collect::<BTreeSet<_>>().len() != self.limitations.len()
            || !self.facets.iter().all(|(name, hash)| !name.is_empty() && name.len() <= 4096 && !name.contains('\0') && (hash.is_empty() || valid_hash(hash)))
            || self.migration_append.as_ref().is_some_and(|proof| !proof.valid_for(self, engine))
        {
            return false;
        }
        let mut names = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let columns_limited = self.limitations.contains(&Limitation::Columns);
        if !self.columns.iter().all(|column| {
            valid_identifier(&column.name)
                && names.insert(column.name.as_str())
                && !column.data_type.is_empty()
                && valid_metadata(&column.data_type)
                && column.default.as_ref().is_none_or(|value| valid_metadata(value))
                && valid_metadata(&column.options)
                && (column.primary_key == 0 || keys.insert(column.primary_key))
        }) || !columns_limited && !keys.iter().copied().eq(1..=keys.len())
        {
            return false;
        }
        if self.migration_indexes.as_ref().is_some_and(|proof| !proof.valid_for(engine, self, &names)) {
            return false;
        }
        let mut foreign_keys = BTreeSet::new();
        self.foreign_keys.iter().all(|key| {
            let mut left = BTreeSet::new();
            valid_identifier(&key.name)
                && foreign_keys.insert(&key.name)
                && valid_identifier(&key.target_schema)
                && valid_identifier(&key.target_name)
                && valid_action(&key.on_update)
                && valid_action(&key.on_delete)
                && matches!(key.match_type.as_str(), "NONE" | "SIMPLE" | "FULL" | "PARTIAL")
                && !key.columns.is_empty()
                && key.columns.iter().all(|pair| {
                    valid_identifier(&pair.from)
                        && left.insert(&pair.from)
                        && (columns_limited || names.contains(pair.from.as_str()))
                        && pair.to.as_deref().is_some_and(valid_identifier)
                })
        })
    }
}

impl AppendProof {
    pub(in super::super) fn witness(&self) -> String {
        use std::fmt::Write as _;

        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(b"codeyard-native-migration-append-v1");
        digest.update(self.structure.as_bytes());
        for column in &self.columns {
            digest.update(column.declaration.as_bytes());
        }
        let mut hex = String::with_capacity(64);
        for byte in digest.finish().as_ref() {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    fn valid_for(&self, table: &SchemaTable, engine: Engine) -> bool {
        table.object.kind == "table"
            && valid_hash(&self.structure)
            && self.columns.len() == table.columns.len()
            && self.columns.iter().zip(&table.columns).all(|(proof, column)| {
                proof.name == column.name
                    && valid_hash(&proof.declaration)
                    && proof.add_type.is_none_or(|kind| kind.sql_for(engine, &column.data_type).is_some())
                    && (proof.add_default.is_none() || proof.signed_default(engine, column).is_some())
                    && (proof.add_default_constraint.is_none() || proof.default_constraint_facet(engine, table).is_some())
            })
    }
}

impl AppendColumn {
    /// Validate both the canonical witness and the independent catalog default.
    pub(in super::super) fn signed_default(&self, engine: Engine, column: &SchemaColumn) -> Option<i64> {
        if column.nullable || column.primary_key != 0 {
            return None;
        }
        let options = serde_json::from_str::<[Option<&str>; 3]>(&column.options).ok()?;
        if options[0] != Some("")
            || options[2].is_some()
            || options[1].is_some_and(|option| !option.is_empty())
            || engine == Engine::Postgres && options[1].is_none()
        {
            return None;
        }
        let canonical = self.add_default.as_deref()?;
        let value: i64 = canonical.parse().ok()?;
        if canonical != value.to_string() {
            return None;
        }
        if !self.add_type?.accepts_signed_integer(engine, value) {
            return None;
        }
        let default = column.default.as_deref()?;
        let matches = match engine {
            Engine::Postgres if i32::try_from(value).is_err() => default == format!("'{value}'::bigint"),
            Engine::Postgres if value < 0 => default == format!("'{value}'::integer"),
            _ => default == canonical,
        };
        matches.then_some(value)
    }

    pub(in super::super) fn default_constraint_facet(&self, engine: Engine, table: &SchemaTable) -> Option<String> {
        let name = self.add_default_constraint.as_deref()?;
        if engine != Engine::Postgres || self.add_default.is_none() || name.len() > 63 || name != format!("{}_{}_not_null", table.object.name, self.name) {
            return None;
        }
        let key = format!("constraint {name}");
        let digest = table.facets.get(&key)?;
        let quoted = format!("NOT NULL \"{}\"", self.name.replace('"', "\"\""));
        let bare = format!("NOT NULL {}", self.name);
        (matches_definition_hash(digest, &quoted) || matches_definition_hash(digest, &bare)).then_some(key)
    }
}

fn matches_definition_hash(expected: &str, definition: &str) -> bool {
    let actual = ring::digest::digest(&ring::digest::SHA256, definition.as_bytes());
    let hex = b"0123456789abcdef";
    let (pairs, remainder) = expected.as_bytes().as_chunks::<2>();
    remainder.is_empty()
        && pairs.len() == actual.as_ref().len()
        && pairs.iter().zip(actual.as_ref()).all(|(pair, byte)| *pair == [hex[usize::from(byte >> 4)], hex[usize::from(byte & 15)]])
}

impl IndexProof {
    fn valid_for(&self, engine: Engine, table: &SchemaTable, columns: &BTreeSet<&str>) -> bool {
        let mut names = BTreeSet::new();
        if table.object.kind != "table"
            || !valid_hash(&self.structure)
            || !self.indexes.iter().all(|index| valid_identifier(&index.name) && names.insert(&index.name) && index.valid_columns(columns))
        {
            return false;
        }
        match (engine, &self.definitions) {
            (Engine::Postgres, None) => self.indexes.iter().all(|index| table.facets.contains_key(&format!("index {}", index.name))),
            (Engine::Mysql, Some(_)) => table.is_complete() && table.migration_append.is_some() && self.mysql_facets(table).is_some(),
            _ => false,
        }
    }

    /// Pair every exact MySQL index name with its contiguous catalog positions.
    pub(in super::super) fn mysql_facets<'a>(&self, table: &'a SchemaTable) -> Option<BTreeMap<String, BTreeMap<usize, &'a str>>> {
        let definitions = self.definitions.as_ref()?;
        let mut facets: BTreeMap<String, BTreeMap<usize, &str>> = BTreeMap::new();
        for (name, hash) in table.facets.iter().filter_map(|(key, hash)| key.strip_prefix("index ").map(|name| (name, hash))) {
            let (name, position): (String, usize) = serde_json::from_str(name).ok()?;
            if !valid_mysql_index_name(&name)
                || name != "PRIMARY" && name.eq_ignore_ascii_case("PRIMARY")
                || !valid_hash(hash)
                || facets.entry(name).or_default().insert(position, hash).is_some()
            {
                return None;
            }
        }
        let mut folded = BTreeSet::new();
        if !facets.iter().all(|(name, positions)| folded.insert(name.to_ascii_lowercase()) && positions.keys().copied().eq(1..=positions.len()))
            || !facets.keys().filter(|name| name.as_str() != "PRIMARY").eq(definitions.keys())
            || !definitions.values().all(|digest| valid_hash(digest))
            || !self
                .indexes
                .iter()
                .all(|index| definitions.contains_key(&index.name) && facets.get(&index.name).is_some_and(|positions| positions.len() == index.columns.len()))
        {
            return None;
        }
        Some(facets)
    }
}

fn valid_mysql_index_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.is_ascii() && !name.chars().any(char::is_control)
}

impl SimpleIndex {
    pub(in super::super) fn valid_columns(&self, columns: &BTreeSet<&str>) -> bool {
        let mut keys = BTreeSet::new();
        !self.columns.is_empty() && self.columns.iter().all(|column| columns.contains(column.as_str()) && keys.insert(column))
    }
}

impl AppendType {
    pub(super) fn accepts_signed_integer(self, engine: Engine, value: i64) -> bool {
        use AppendType::*;

        match (engine, self) {
            (Engine::Mysql, MysqlTinyint) => i8::try_from(value).is_ok(),
            (Engine::Mysql, MysqlSmallint) | (Engine::Postgres, PgSmallint) => i16::try_from(value).is_ok(),
            (Engine::Mysql, MysqlMediumint) => (-8_388_608..=8_388_607).contains(&value),
            (Engine::Mysql, MysqlInteger) | (Engine::Postgres, PgInteger) => i32::try_from(value).is_ok(),
            (Engine::Mysql, MysqlBigint) | (Engine::Postgres, PgBigint) => true,
            _ => false,
        }
    }

    /// Reconstruct a built-in type from the proof tag and exact catalog spelling.
    pub(in super::super) fn sql_for(self, engine: Engine, data_type: &str) -> Option<Cow<'static, str>> {
        use AppendType::*;

        let (catalog, alternate, sql) = match (engine, self) {
            (Engine::Postgres, PgBoolean) => ("boolean", None, "pg_catalog.bool"),
            (Engine::Postgres, PgSmallint) => ("smallint", None, "pg_catalog.int2"),
            (Engine::Postgres, PgInteger) => ("integer", None, "pg_catalog.int4"),
            (Engine::Postgres, PgBigint) => ("bigint", None, "pg_catalog.int8"),
            (Engine::Postgres, PgReal) => ("real", None, "pg_catalog.float4"),
            (Engine::Postgres, PgDoublePrecision) => ("double precision", None, "pg_catalog.float8"),
            (Engine::Postgres, PgBytea) => ("bytea", None, "pg_catalog.bytea"),
            (Engine::Postgres, PgDate) => ("date", None, "pg_catalog.date"),
            (Engine::Postgres, PgUuid) => ("uuid", None, "pg_catalog.uuid"),
            (Engine::Postgres, PgJson) => ("json", None, "pg_catalog.json"),
            (Engine::Postgres, PgJsonb) => ("jsonb", None, "pg_catalog.jsonb"),
            (Engine::Postgres, PgNumeric) => return decimal_sql(data_type, "numeric", "pg_catalog.numeric", 1000, 1000),
            (Engine::Postgres, PgTimestamp) => {
                return time_sql(data_type, "timestamp", " without time zone", "pg_catalog.timestamp", 0);
            }
            (Engine::Postgres, PgTimestamptz) => {
                return time_sql(data_type, "timestamp", " with time zone", "pg_catalog.timestamptz", 0);
            }
            (Engine::Mysql, MysqlTinyint) => ("tinyint", Some("tinyint(4)"), "TINYINT"),
            (Engine::Mysql, MysqlSmallint) => ("smallint", Some("smallint(6)"), "SMALLINT"),
            (Engine::Mysql, MysqlMediumint) => ("mediumint", Some("mediumint(9)"), "MEDIUMINT"),
            (Engine::Mysql, MysqlInteger) => ("int", Some("int(11)"), "INT"),
            (Engine::Mysql, MysqlBigint) => ("bigint", Some("bigint(20)"), "BIGINT"),
            (Engine::Mysql, MysqlDate) => ("date", None, "DATE"),
            (Engine::Mysql, MysqlDecimal) => return decimal_sql(data_type, "decimal", "DECIMAL", 65, 30),
            (Engine::Mysql, MysqlDatetime) => return time_sql(data_type, "datetime", "", "DATETIME", 1),
            (Engine::Mysql, MysqlTimestamp) => return time_sql(data_type, "timestamp", "", "TIMESTAMP", 1),
            (Engine::SqlServer, SqlserverTinyint) => ("tinyint", None, "tinyint"),
            (Engine::SqlServer, SqlserverSmallint) => ("smallint", None, "smallint"),
            (Engine::SqlServer, SqlserverInt) => ("int", None, "int"),
            (Engine::SqlServer, SqlserverBigint) => ("bigint", None, "bigint"),
            (Engine::SqlServer, SqlserverBit) => ("bit", None, "bit"),
            (Engine::SqlServer, SqlserverFloat) => ("float", None, "float"),
            (Engine::SqlServer, SqlserverReal) => ("real", None, "real"),
            (Engine::SqlServer, SqlserverMoney) => ("money", None, "money"),
            (Engine::SqlServer, SqlserverSmallmoney) => ("smallmoney", None, "smallmoney"),
            (Engine::SqlServer, SqlserverDate) => ("date", None, "date"),
            (Engine::SqlServer, SqlserverDatetime) => ("datetime", None, "datetime"),
            (Engine::SqlServer, SqlserverSmalldatetime) => ("smalldatetime", None, "smalldatetime"),
            (Engine::SqlServer, SqlserverUniqueidentifier) => ("uniqueidentifier", None, "uniqueidentifier"),
            (Engine::SqlServer, SqlserverDecimal) => return decimal_sql(data_type, "decimal", "decimal", 38, 38),
            (Engine::SqlServer, SqlserverNumeric) => return decimal_sql(data_type, "numeric", "numeric", 38, 38),
            (Engine::SqlServer, SqlserverTime) => return sized_sql(data_type, "time", 0, 7, false),
            (Engine::SqlServer, SqlserverDatetime2) => return sized_sql(data_type, "datetime2", 0, 7, false),
            (Engine::SqlServer, SqlserverDatetimeoffset) => return sized_sql(data_type, "datetimeoffset", 0, 7, false),
            (Engine::SqlServer, SqlserverVarchar) => return sized_sql(data_type, "varchar", 1, 8000, true),
            (Engine::SqlServer, SqlserverNvarchar) => return sized_sql(data_type, "nvarchar", 1, 4000, true),
            (Engine::SqlServer, SqlserverChar) => return sized_sql(data_type, "char", 1, 8000, false),
            (Engine::SqlServer, SqlserverNchar) => return sized_sql(data_type, "nchar", 1, 4000, false),
            (Engine::SqlServer, SqlserverVarbinary) => return sized_sql(data_type, "varbinary", 1, 8000, true),
            (Engine::SqlServer, SqlserverBinary) => return sized_sql(data_type, "binary", 1, 8000, false),
            _ => return None,
        };
        (data_type == catalog || alternate == Some(data_type)).then_some(Cow::Borrowed(sql))
    }
}

fn decimal_sql(data_type: &str, catalog: &str, sql: &str, max_precision: u16, max_scale: u16) -> Option<Cow<'static, str>> {
    let spec = type_spec(data_type, catalog)?;
    let (precision, scale) = spec.split_once(',')?;
    let precision = canonical_uint(precision, 1, max_precision)?;
    let scale = canonical_uint(scale, 0, max_scale.min(precision))?;
    Some(Cow::Owned(format!("{sql}({precision},{scale})")))
}

fn time_sql(data_type: &str, catalog: &str, suffix: &str, sql: &'static str, min_precision: u16) -> Option<Cow<'static, str>> {
    let spelling = data_type.strip_suffix(suffix)?;
    if spelling == catalog {
        return Some(Cow::Borrowed(sql));
    }
    let precision = canonical_uint(type_spec(spelling, catalog)?, min_precision, 6)?;
    Some(Cow::Owned(format!("{sql}({precision})")))
}

/// A SQL Server type with one size, as the catalog spells it: `name(size)`, or `name(max)` where `max` is allowed.
fn sized_sql(data_type: &str, catalog: &str, min: u16, max: u16, allows_max: bool) -> Option<Cow<'static, str>> {
    let spec = type_spec(data_type, catalog)?;
    if allows_max && spec == "max" {
        return Some(Cow::Owned(format!("{catalog}(max)")));
    }
    let size = canonical_uint(spec, min, max)?;
    Some(Cow::Owned(format!("{catalog}({size})")))
}

fn type_spec<'a>(data_type: &'a str, catalog: &str) -> Option<&'a str> {
    data_type.strip_prefix(catalog)?.strip_prefix('(')?.strip_suffix(')')
}

fn canonical_uint(text: &str, min: u16, max: u16) -> Option<u16> {
    if text.len() > 4 || text.len() > 1 && text.starts_with('0') || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u16>().ok().filter(|value| (min..=max).contains(value))
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn valid_names(names: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    names.len() <= MAX_SCHEMAS && names.iter().all(|name| valid_identifier(name) && seen.insert(name))
}

fn valid_metadata(text: &str) -> bool {
    !text.contains('\0')
}

fn valid_action(text: &str) -> bool {
    matches!(text, "NO ACTION" | "RESTRICT" | "CASCADE" | "SET NULL" | "SET DEFAULT")
}

fn read_index_definitions<'de, D>(deserializer: D) -> Result<Option<BTreeMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    read_facets(deserializer).map(Some)
}

fn read_optional_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn read_facets<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error as _, MapAccess, Visitor};

    struct Facets;
    impl<'de> Visitor<'de> for Facets {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("unique catalog facet names")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut result = BTreeMap::new();
            while let Some((name, hash)) = map.next_entry()? {
                if result.insert(name, hash).is_some() {
                    return Err(A::Error::custom("duplicate catalog facet"));
                }
            }
            Ok(result)
        }
    }
    deserializer.deserialize_map(Facets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn snapshot() -> serde_json::Value {
        json!({
            "engine":"postgres", "schema_name":"App.Schema", "namespaces":["App.Schema","Empty"], "scope_complete":true, "tables":[{
                "object":{"schema":"App.Schema","name":"Quoted table","kind":"table"},
                "columns":[{"name":"Key","type":"bigint","nullable":false,"default":null,"primary_key":1,"options":""}],
                "facets":{"object definition":"f".repeat(64)},
                "foreign_keys":[{"name":"Parent Key", "target_schema":"App.Schema","target_name":"Parent",
                    "columns":[{"from":"Key","to":"id"}], "on_update":"NO ACTION","on_delete":"CASCADE","match":"SIMPLE"}]
            }]
        })
    }

    #[test]
    fn bulk_schema_receipt_validates_exact_scope_and_unique_metadata() {
        let parse = |value| serde_json::from_value::<SchemaSnapshot>(value).unwrap();
        let value = snapshot();
        let complete = parse(value.clone());
        assert!(complete.valid_for(Engine::Postgres, "App.Schema"));
        assert!(complete.is_complete());
        assert!(!complete.valid_for(Engine::Postgres, "app.schema"));
        assert!(!complete.valid_for(Engine::Mysql, "App.Schema"));

        let mut invalid = value.clone();
        invalid["tables"][0]["object"]["schema"] = json!("Elsewhere");
        assert!(!parse(invalid).valid_for(Engine::Postgres, "App.Schema"));
        let mut invalid = value.clone();
        invalid["namespaces"] = json!(["App.Schema", "App.Schema"]);
        assert!(!parse(invalid).valid_for(Engine::Postgres, "App.Schema"));
        let mut invalid = value.clone();
        invalid["tables"][0]["columns"].as_array_mut().unwrap().push(value["tables"][0]["columns"][0].clone());
        assert!(!parse(invalid).valid_for(Engine::Postgres, "App.Schema"));
        let mut invalid = value;
        invalid["tables"][0]["foreign_keys"][0]["columns"][0]["from"] = json!("Missing");
        assert!(!parse(invalid).valid_for(Engine::Postgres, "App.Schema"));
    }

    #[test]
    fn sql_server_snapshots_are_accepted_for_their_engine_only() {
        let mut value = snapshot();
        value["engine"] = json!("sqlserver");
        value["tables"][0]["columns"][0]["options"] = json!(r#"["IDENTITY(1,1)","","SQL_Latin1_General_CP1_CI_AS"]"#);
        let snapshot = serde_json::from_value::<SchemaSnapshot>(value).unwrap();
        assert!(supports_schema_snapshot(Engine::SqlServer));
        assert!(snapshot.valid_for(Engine::SqlServer, "App.Schema"));
        assert!(!snapshot.valid_for(Engine::Postgres, "App.Schema"));
        assert!(!snapshot.valid_for(Engine::Mysql, "App.Schema"));
    }

    #[test]
    fn incomplete_scope_is_explicit_and_empty_namespace_is_valid() {
        let mut value = snapshot();
        value["scope_complete"] = json!(false);
        value["tables"][0]["limitations"] = json!(["foreign_keys", "triggers"]);
        let limited = serde_json::from_value::<SchemaSnapshot>(value.clone()).unwrap();
        assert!(limited.valid_for(Engine::Postgres, "App.Schema"));
        assert!(!limited.is_complete());
        value["schema_name"] = json!("Empty");
        value["scope_complete"] = json!(true);
        value["tables"] = json!([]);
        let empty = serde_json::from_value::<SchemaSnapshot>(value).unwrap();
        assert!(empty.valid_for(Engine::Postgres, "Empty"));
        assert!(empty.is_complete());

        let mut value = snapshot();
        let marker = "abcdef".repeat(10) + "abcd";
        value["tables"][0]["facets"]["object definition"] = json!(marker);
        let encoded =
            value.to_string().replace(&format!(r#""object definition":"{marker}""#), &format!(r#""object definition":"{marker}","object definition":"""#));
        assert!(serde_json::from_str::<SchemaSnapshot>(&encoded).is_err());
    }

    #[test]
    fn migration_append_proof_matches_engine_and_physical_columns() {
        let parse = |value| serde_json::from_value::<SchemaSnapshot>(value).unwrap();
        let mut value = snapshot();
        value["tables"][0]["migration_append"] =
            json!({"structure":"a".repeat(64),"columns":[{"name":"Key","declaration":"b".repeat(64),"add_type":"pg_bigint"}]});
        assert!(parse(value.clone()).valid_for(Engine::Postgres, "App.Schema"));
        for (field, invalid) in [("name", "key"), ("declaration", "not a hash"), ("add_type", "mysql_bigint")] {
            let mut wrong = value.clone();
            wrong["tables"][0]["migration_append"]["columns"][0][field] = json!(invalid);
            assert!(!parse(wrong).valid_for(Engine::Postgres, "App.Schema"), "{field}");
        }
        value["tables"][0]["migration_append"]["columns"] = json!([]);
        assert!(!parse(value).valid_for(Engine::Postgres, "App.Schema"));
    }

    #[test]
    fn migration_append_validates_exact_signed_integer_defaults() {
        for (engine, kind, data_type, witness, catalog, valid) in [
            (Engine::Postgres, "pg_smallint", "smallint", "-32768", "'-32768'::integer", true),
            (Engine::Postgres, "pg_integer", "integer", "2147483647", "2147483647", true),
            (Engine::Postgres, "pg_bigint", "bigint", "-9223372036854775808", "'-9223372036854775808'::bigint", true),
            (Engine::Postgres, "pg_bigint", "bigint", "9223372036854775807", "'9223372036854775807'::bigint", true),
            (Engine::Postgres, "pg_smallint", "smallint", "32768", "32768", false),
            (Engine::Postgres, "pg_integer", "integer", "1", "1 + 0", false),
            (Engine::Postgres, "pg_integer", "integer", "-7", "'-7'::bigint", false),
            (Engine::Postgres, "pg_integer", "integer", "-7", "-7", false),
            (Engine::Postgres, "pg_integer", "integer", "0", "'0'::integer", false),
            (Engine::Postgres, "pg_numeric", "numeric(4,2)", "7", "7", false),
            (Engine::Mysql, "mysql_tinyint", "tinyint(4)", "-128", "-128", true),
            (Engine::Mysql, "mysql_tinyint", "tinyint", "128", "128", false),
            (Engine::Mysql, "mysql_mediumint", "mediumint", "8388607", "8388607", true),
            (Engine::Mysql, "mysql_mediumint", "mediumint(9)", "-8388608", "-8388608", true),
            (Engine::Mysql, "mysql_mediumint", "mediumint", "-8388609", "-8388609", false),
            (Engine::Mysql, "mysql_bigint", "bigint", "9223372036854775808", "9223372036854775808", false),
            (Engine::Mysql, "mysql_integer", "int", "7", "'7'", false),
            (Engine::Mysql, "mysql_integer", "int", "7", "8", false),
            (Engine::Mysql, "mysql_integer", "int", "07", "07", false),
            (Engine::Mysql, "mysql_integer", "int", "+7", "+7", false),
            (Engine::Mysql, "mysql_integer", "int", "-0", "-0", false),
            (Engine::Mysql, "mysql_integer", "int", "7; DELETE FROM t", "7; DELETE FROM t", false),
        ] {
            let column = serde_json::from_value(json!({
                "name":"count","type":data_type,"nullable":false,"default":catalog,"primary_key":0,"options":"[\"\",\"\",null]"
            }))
            .unwrap();
            let proof: AppendColumn = serde_json::from_value(json!({
                "name":"count","declaration":"b".repeat(64),"add_type":kind,"add_default":witness
            }))
            .unwrap();
            assert_eq!(proof.signed_default(engine, &column).is_some(), valid, "{kind} {witness} {catalog}");
        }
        for key in ["add_default", "add_default_constraint"] {
            let mut proof = json!({"name":"count","declaration":"b".repeat(64),"add_type":"pg_integer"});
            proof[key] = serde_json::Value::Null;
            assert!(serde_json::from_value::<AppendColumn>(proof).is_err(), "{key}");
        }
    }

    #[test]
    fn sql_server_append_types_follow_the_catalog_spelling() {
        use AppendType::*;

        for (kind, declaration, expected) in [
            (SqlserverInt, "int", "int"),
            (SqlserverUniqueidentifier, "uniqueidentifier", "uniqueidentifier"),
            (SqlserverDecimal, "decimal(38,38)", "decimal(38,38)"),
            (SqlserverDatetime2, "datetime2(0)", "datetime2(0)"),
            (SqlserverDatetimeoffset, "datetimeoffset(7)", "datetimeoffset(7)"),
            (SqlserverNvarchar, "nvarchar(max)", "nvarchar(max)"),
            (SqlserverNvarchar, "nvarchar(4000)", "nvarchar(4000)"),
            (SqlserverVarbinary, "varbinary(8000)", "varbinary(8000)"),
            (SqlserverChar, "char(1)", "char(1)"),
            (SqlserverMoney, "money", "money"),
            (SqlserverSmalldatetime, "smalldatetime", "smalldatetime"),
        ] {
            assert_eq!(kind.sql_for(Engine::SqlServer, declaration).as_deref(), Some(expected), "{declaration}");
        }
        for (engine, kind, declaration) in [
            (Engine::SqlServer, SqlserverInt, "bigint"),
            (Engine::SqlServer, SqlserverDecimal, "decimal(39,0)"),
            (Engine::SqlServer, SqlserverDatetime2, "datetime2(8)"),
            (Engine::SqlServer, SqlserverDatetime2, "datetime2"),
            (Engine::SqlServer, SqlserverNvarchar, "nvarchar(4001)"),
            (Engine::SqlServer, SqlserverNchar, "nchar(max)"),
            (Engine::SqlServer, SqlserverVarchar, "varchar(0)"),
            (Engine::SqlServer, SqlserverVarchar, "varchar(08)"),
            (Engine::SqlServer, MysqlInteger, "int"),
            (Engine::Postgres, SqlserverInt, "int"),
        ] {
            assert!(kind.sql_for(engine, declaration).is_none(), "{declaration}");
        }

        let mut value = snapshot();
        value["engine"] = json!("sqlserver");
        value["tables"][0]["columns"][0]["type"] = json!("nvarchar(40)");
        value["tables"][0]["migration_append"] = json!({"structure": "a".repeat(64), "columns": value["tables"][0]["columns"].as_array().unwrap().iter()
            .enumerate().map(|(index, column)| json!({"name": column["name"], "declaration": "b".repeat(64),
                "add_type": if index == 0 { json!("sqlserver_nvarchar") } else { serde_json::Value::Null }})).collect::<Vec<_>>()});
        for column in value["tables"][0]["migration_append"]["columns"].as_array_mut().unwrap() {
            if column["add_type"].is_null() {
                column.as_object_mut().unwrap().remove("add_type");
            }
        }
        let snapshot = serde_json::from_value::<SchemaSnapshot>(value).unwrap();
        assert!(snapshot.valid_for(Engine::SqlServer, "App.Schema"));
    }

    #[test]
    fn a_driver_snapshot_from_sql_server_2022_is_read_with_its_append_proofs() {
        // Captured from the driver's live SQL Server test (`DATAFLECT_SQLSERVER_SNAPSHOT_OUT`).
        let snapshot: SchemaSnapshot = serde_json::from_str(include_str!("testdata/sqlserver_schema_snapshot.json")).unwrap();
        assert!(snapshot.valid_for(Engine::SqlServer, "msrc"));
        assert!(snapshot.is_complete());
        let table = |name: &str| snapshot.tables.iter().find(|table| table.object.name == name).unwrap();
        let orders = table("orders").migration_append.as_ref().unwrap();
        let kinds: Vec<_> = orders.columns.iter().map(|column| column.add_type).collect();
        use AppendType::*;
        assert_eq!(kinds, [None, Some(SqlserverNvarchar), Some(SqlserverNvarchar), Some(SqlserverDecimal), Some(SqlserverDatetime2), Some(SqlserverVarbinary)]);
        let sql: Vec<_> = orders
            .columns
            .iter()
            .zip(&table("orders").columns)
            .filter_map(|(proof, column)| proof.add_type?.sql_for(Engine::SqlServer, &column.data_type))
            .collect();
        assert_eq!(sql, ["nvarchar(20)", "nvarchar(40)", "decimal(10,2)", "datetime2(3)", "varbinary(16)"]);
        // Constraints SQL Server named are named by what they are.
        let facets: Vec<_> = table("plain").facets.keys().map(String::as_str).collect();
        assert!(facets.contains(&"index primary key") && facets.contains(&"constraint default [qty]") && facets.contains(&"index unique [code]"), "{facets:?}");
        assert_eq!(table("plain_child").foreign_keys[0].name, "([pid]) [plain]([id])");
        // A system-versioned table and its history have no proof.
        assert!(table("timed").migration_append.is_none() && table("timed_history").migration_append.is_none());
    }

    #[test]
    fn migration_append_validates_bounded_numeric_and_temporal_catalog_declarations() {
        use AppendType::*;
        use Engine::{Mysql, Postgres};

        for (engine, kind, declaration, expected) in [
            (Postgres, PgNumeric, "numeric(1,0)", "pg_catalog.numeric(1,0)"),
            (Postgres, PgNumeric, "numeric(1000,1000)", "pg_catalog.numeric(1000,1000)"),
            (Postgres, PgTimestamp, "timestamp without time zone", "pg_catalog.timestamp"),
            (Postgres, PgTimestamp, "timestamp(0) without time zone", "pg_catalog.timestamp(0)"),
            (Postgres, PgTimestamptz, "timestamp with time zone", "pg_catalog.timestamptz"),
            (Postgres, PgTimestamptz, "timestamp(6) with time zone", "pg_catalog.timestamptz(6)"),
            (Mysql, MysqlDecimal, "decimal(1,0)", "DECIMAL(1,0)"),
            (Mysql, MysqlDecimal, "decimal(65,30)", "DECIMAL(65,30)"),
            (Mysql, MysqlDatetime, "datetime", "DATETIME"),
            (Mysql, MysqlDatetime, "datetime(1)", "DATETIME(1)"),
            (Mysql, MysqlDatetime, "datetime(6)", "DATETIME(6)"),
            (Mysql, MysqlTimestamp, "timestamp", "TIMESTAMP"),
            (Mysql, MysqlTimestamp, "timestamp(6)", "TIMESTAMP(6)"),
        ] {
            assert_eq!(kind.sql_for(engine, declaration).as_deref(), Some(expected), "{declaration}");
        }

        for (engine, kind, declaration) in [
            (Postgres, PgNumeric, "numeric"),
            (Postgres, PgNumeric, "numeric(0,0)"),
            (Postgres, PgNumeric, "numeric(1,2)"),
            (Postgres, PgNumeric, "numeric(1001,0)"),
            (Postgres, PgNumeric, "numeric(5,-1)"),
            (Postgres, PgNumeric, "numeric(5, 1)"),
            (Postgres, PgNumeric, "numeric(٥,1)"),
            (Postgres, PgNumeric, "numeric(05,1)"),
            (Postgres, PgNumeric, "numeric(5,+1)"),
            (Postgres, PgNumeric, "numeric(5,01)"),
            (Postgres, PgNumeric, "numeric(5,1)); DROP TABLE items; --"),
            (Postgres, PgTimestamp, "timestamp(3) with time zone"),
            (Postgres, PgTimestamp, "timestamp(0) without time zone[]"),
            (Postgres, PgTimestamptz, "timestamp(7) with time zone"),
            (Postgres, PgTimestamptz, "timestamp(1) with time zone "),
            (Mysql, MysqlDecimal, "decimal(66,0)"),
            (Mysql, MysqlDecimal, "decimal(65,31)"),
            (Mysql, MysqlDecimal, "decimal(2,3)"),
            (Mysql, MysqlDecimal, "decimal(6,3) unsigned"),
            (Mysql, MysqlDatetime, "datetime(0)"),
            (Mysql, MysqlDatetime, "datetime(7)"),
            (Mysql, MysqlDatetime, "datetime()"),
            (Mysql, MysqlDatetime, "DATETIME"),
            (Mysql, MysqlTimestamp, "timestamp(0)"),
            (Mysql, MysqlTimestamp, "timestamp(1) with time zone"),
            (Mysql, PgTimestamptz, "timestamp(6) with time zone"),
            (Postgres, MysqlDatetime, "datetime(6)"),
        ] {
            assert!(kind.sql_for(engine, declaration).is_none(), "{declaration}");
        }

        let mut value = snapshot();
        value["tables"][0]["columns"][0]["type"] = json!("numeric(5,2)");
        value["tables"][0]["migration_append"] =
            json!({"structure":"a".repeat(64),"columns":[{"name":"Key","declaration":"b".repeat(64),"add_type":"pg_numeric"}]});
        let parse = |value| serde_json::from_value::<SchemaSnapshot>(value).unwrap();
        assert!(parse(value.clone()).valid_for(Postgres, "App.Schema"));
        value["tables"][0]["columns"][0]["type"] = json!("numeric(5,-2)");
        assert!(!parse(value).valid_for(Postgres, "App.Schema"));
    }

    #[test]
    fn migration_index_receipt_requires_complete_ordered_namespace_and_known_distinct_keys() {
        let mut value = snapshot();
        value["migration_relation_names"] = json!(["Lookup", "Quoted table", "sequence"]);
        value["tables"][0]["facets"]["index Lookup"] = json!("e".repeat(64));
        value["tables"][0]["migration_indexes"] = json!({
            "structure":"a".repeat(64), "indexes":[{"name":"Lookup","columns":["Key"]}]
        });
        let valid = |value| serde_json::from_value::<SchemaSnapshot>(value).unwrap().valid_for(Engine::Postgres, "App.Schema");
        assert!(valid(value.clone()));
        for (pointer, replacement) in [
            ("/scope_complete", json!(false)),
            ("/migration_relation_names", Value::Null),
            ("/migration_relation_names", json!(["Quoted table", "Lookup"])),
            ("/migration_relation_names", json!(["Lookup", "Lookup", "Quoted table"])),
            ("/migration_relation_names", json!(["Quoted table"])),
            ("/migration_relation_names", json!(["Lookup"])),
            ("/tables/0/migration_indexes/structure", json!("invalid")),
            ("/tables/0/migration_indexes/indexes/0/name", json!("sequence")),
            ("/tables/0/migration_indexes/indexes/0/columns", json!([])),
            ("/tables/0/migration_indexes/indexes/0/columns", json!(["Key", "Key"])),
            ("/tables/0/migration_indexes/indexes/0/columns", json!(["key"])),
            ("/tables/0/migration_indexes/indexes", json!([{"name":"Lookup","columns":["Key"]},{"name":"Lookup","columns":["Key"]}])),
        ] {
            let mut invalid = value.clone();
            *invalid.pointer_mut(pointer).unwrap() = replacement;
            assert!(!valid(invalid), "{pointer}");
        }

        let mut oversized = value;
        oversized["migration_relation_names"] =
            json!((0..MAX_RECORDS).map(|id| format!("{id:05}")).chain(["Lookup".into(), "Quoted table".into()]).collect::<Vec<_>>());
        assert!(!valid(oversized));
    }

    #[test]
    fn mysql_migration_index_receipt_validates_exact_raw_definitions_and_all_positions() {
        let mut value = snapshot();
        value["engine"] = json!("mysql");
        value["namespaces"] = json!(["App.Schema"]);
        value["migration_relation_names"] = Value::Null;
        value["tables"][0]["facets"]["index [\"PRIMARY\", 1]"] = json!("e".repeat(64));
        value["tables"][0]["facets"]["index [\"lookup\", 1]"] = json!("f".repeat(64));
        value["tables"][0]["migration_append"] = json!({"structure":"a".repeat(64),"columns":[{"name":"Key","declaration":"b".repeat(64)}]});
        value["tables"][0]["migration_indexes"] = json!({
            "structure":"a".repeat(64),
            "definitions":{"lookup":"b".repeat(64)},
            "indexes":[{"name":"lookup","columns":["Key"]}]
        });
        let valid = |value| serde_json::from_value::<SchemaSnapshot>(value).is_ok_and(|snapshot| snapshot.valid_for(Engine::Mysql, "App.Schema"));
        assert!(valid(value.clone()));
        for (pointer, replacement) in [
            ("/scope_complete", json!(false)),
            ("/migration_relation_names", json!(["Quoted table", "lookup"])),
            ("/tables/0/migration_append", Value::Null),
            ("/tables/0/migration_indexes/definitions", Value::Null),
            ("/tables/0/migration_indexes/definitions", json!({})),
            ("/tables/0/migration_indexes/definitions", json!({"Lookup":"b".repeat(64)})),
            ("/tables/0/migration_indexes/definitions/lookup", json!("not a hash")),
            ("/tables/0/migration_indexes/indexes/0/columns", json!(["Key", "Key"])),
        ] {
            let mut invalid = value.clone();
            *invalid.pointer_mut(pointer).unwrap_or_else(|| panic!("missing fixture field {pointer}")) = replacement;
            assert!(!valid(invalid), "{pointer}");
        }
        for (replacement, remove_existing) in [
            ("index [\"lookup\", 0]", true),
            ("index [\"lookup\", 2]", true),
            ("index [\"lookup\",1]", false), // Same identity despite different JSON whitespace.
            ("index [\"lookup\",1,2]", true),
            ("index [\"Lookup\",2]", false), // Case-fold collision.
            ("index [\"tempé\",1]", false),
            ("index [\"line\\nfeed\",1]", false),
        ] {
            let mut invalid = value.clone();
            let facets = invalid["tables"][0]["facets"].as_object_mut().unwrap();
            if remove_existing {
                facets.remove("index [\"lookup\", 1]");
            }
            facets.insert(replacement.into(), json!("f".repeat(64)));
            assert!(!valid(invalid), "{replacement}");
        }
        let digest = "b".repeat(64);
        let duplicate = value
            .to_string()
            .replace(&format!(r#""definitions":{{"lookup":"{digest}"}}"#), &format!(r#""definitions":{{"lookup":"{digest}","lookup":"{digest}"}}"#));
        assert!(serde_json::from_str::<SchemaSnapshot>(&duplicate).is_err());
    }
}
