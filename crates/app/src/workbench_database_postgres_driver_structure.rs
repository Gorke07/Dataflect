//! A bounded relation structure report from the companion.

use std::collections::HashSet;

use database::QueryCancellation;
use serde::Deserialize;

use super::{Endpoint, Engine, ProbeError, RemoteRelation, Request, run, valid_identifier, valid_identifier_for_engine, valid_relation};

const RESPONSE_BYTES: u64 = 1024 * 1024;
const ROWS: usize = 200;
const TEXT_BYTES: usize = 4096;
const VIEW_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelationStructure {
    pub(crate) relation: RemoteRelation,
    pub(crate) columns: Vec<StructureColumn>,
    pub(crate) constraints: Vec<StructureConstraint>,
    pub(crate) indexes: Vec<StructureIndexPart>,
    pub(crate) definition: Option<StructureText>,
    pub(crate) columns_truncated: bool,
    pub(crate) constraints_truncated: bool,
    pub(crate) indexes_truncated: bool,
    /// TimescaleDB details of a hypertable or a continuous aggregate (PostgreSQL only). Details the app cannot read
    /// are dropped rather than refusing the report: they only add to it.
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) timescale: Option<Timescale>,
    /// ClickHouse's engine, keys and column codecs (ClickHouse only, always sent for it). Checked strictly: it
    /// describes how the table stores and orders its rows, and the grid's paging relies on the sorting key.
    #[serde(default)]
    pub(crate) clickhouse: Option<ClickHouseDetails>,
    /// A Redis key's type, encoding, expiry, memory and length (Redis only, always sent for it). Checked strictly: it
    /// is the whole description of a key, which has no constraints, indexes or definition.
    #[serde(default)]
    pub(crate) redis: Option<RedisDetails>,
    /// A MongoDB collection's sampled fields, options and estimated count (MongoDB only, always sent for it). Checked
    /// strictly: with the indexes it is the whole description of a collection, which has no constraints or
    /// definition.
    #[serde(default)]
    pub(crate) mongodb: Option<MongoDetails>,
}

/// MongoDB's own description of a collection, view or time series collection (`relation-structure` for MongoDB).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MongoDetails {
    /// What `listCollections` answers: `collection`, `view` or `timeseries`.
    #[serde(rename = "type")]
    pub(crate) collection_type: String,
    /// The count from the collection's metadata; only for a collection.
    #[serde(default)]
    pub(crate) estimated_count: Option<i64>,
    /// The documents `$sample` read for `fields` (at most 100).
    pub(crate) sampled: u32,
    pub(crate) fields: Vec<MongoField>,
    #[serde(default)]
    pub(crate) capped: Option<MongoCapped>,
    #[serde(default)]
    pub(crate) timeseries: Option<MongoTimeSeries>,
    #[serde(default)]
    pub(crate) expire_after_seconds: Option<i64>,
    #[serde(default)]
    pub(crate) validator: Option<StructureText>,
    #[serde(default)]
    pub(crate) validation_level: Option<String>,
    #[serde(default)]
    pub(crate) validation_action: Option<String>,
    /// A view's source collection and pipeline.
    #[serde(default)]
    pub(crate) view_on: Option<String>,
    #[serde(default)]
    pub(crate) pipeline: Option<StructureText>,
}

/// A top-level field of the sample: in how many documents it appeared, and with which BSON types how often.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MongoField {
    pub(crate) name: String,
    pub(crate) count: u32,
    pub(crate) types: Vec<MongoTypeCount>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MongoTypeCount {
    #[serde(rename = "type")]
    pub(crate) name: String,
    pub(crate) count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MongoCapped {
    pub(crate) size: i64,
    #[serde(default)]
    pub(crate) max: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MongoTimeSeries {
    pub(crate) time_field: String,
    #[serde(default)]
    pub(crate) meta_field: Option<String>,
    #[serde(default)]
    pub(crate) granularity: Option<String>,
}

/// The documents the companion samples for a structure.
const MONGODB_SAMPLE: u32 = 100;

impl MongoDetails {
    fn valid_for(&self, structure: &RelationStructure) -> bool {
        let kind = structure.relation.kind.as_str();
        let server_type = match kind {
            "collection" => "collection",
            "view" => "view",
            "time series" => "timeseries",
            _ => return false,
        };
        let name = |text: &str| valid_identifier(text);
        self.collection_type == server_type
            && self.estimated_count.is_some() == (kind == "collection")
            && self.estimated_count.is_none_or(|count| count >= 0)
            && self.sampled <= MONGODB_SAMPLE
            && self.fields.len() <= ROWS
            && self.fields.iter().all(|field| {
                name(&field.name)
                    && (1..=self.sampled).contains(&field.count)
                    && !field.types.is_empty()
                    && field.types.iter().all(|entry| short_text(&entry.name) && entry.count > 0)
                    && field.types.iter().map(|entry| u64::from(entry.count)).sum::<u64>() == u64::from(field.count)
            })
            // The structure's columns are the sampled fields, in the same order.
            && structure.columns.len() == self.fields.len()
            && structure.columns.iter().zip(&self.fields).all(|(column, field)| column.name == field.name && column.default.is_none() && !column.hidden)
            && self.capped.as_ref().is_none_or(|capped| kind == "collection" && capped.size >= 0 && capped.max.is_none_or(|max| max > 0))
            && self.timeseries.is_some() == (kind == "time series")
            && self.timeseries.as_ref().is_none_or(|series| {
                name(&series.time_field) && series.meta_field.as_deref().is_none_or(name) && series.granularity.as_deref().is_none_or(short_text)
            })
            && self.expire_after_seconds.is_none_or(|seconds| seconds >= 0)
            && self.validator.as_ref().is_none_or(|validator| validator.fits(TEXT_BYTES) && !validator.text.is_empty())
            && [&self.validation_level, &self.validation_action].into_iter().all(|text| text.as_deref().is_none_or(short_text))
            && self.view_on.is_some() == (kind == "view")
            && self.view_on.as_deref().is_none_or(name)
            && self.pipeline.is_some() == (kind == "view")
            && self.pipeline.as_ref().is_none_or(|pipeline| pipeline.fits(TEXT_BYTES) && !pipeline.text.is_empty())
            && structure.constraints.is_empty()
            && !structure.constraints_truncated
            && structure.definition.is_none()
            // A view has no indexes of its own.
            && (kind != "view" || structure.indexes.is_empty() && !structure.indexes_truncated)
            && structure.indexes.iter().all(|part| matches!(part.kind.as_str(), "Unique" | "Index"))
    }
}

/// Redis's own description of a key (`relation-structure` for Redis).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RedisDetails {
    /// What `TYPE` answers: `zset` for a sorted set, `ReJSON-RL` for a JSON document.
    #[serde(rename = "type")]
    pub(crate) redis_type: String,
    /// `OBJECT ENCODING`, absent when the login may not read it.
    #[serde(default)]
    pub(crate) encoding: Option<String>,
    /// The time left before the key expires, in milliseconds; absent when it does not expire.
    #[serde(default)]
    pub(crate) ttl_ms: Option<i64>,
    /// `MEMORY USAGE`, absent when the login may not read it.
    #[serde(default)]
    pub(crate) memory_bytes: Option<i64>,
    /// Elements of a collection or bytes of a string; absent for a JSON document.
    #[serde(default)]
    pub(crate) length: Option<i64>,
}

/// A Redis key kind's grid columns and the type each one's structure row names, as the companion reports them.
fn redis_columns(kind: &str) -> Option<(&'static str, &'static [(&'static str, &'static str)])> {
    Some(match kind {
        "string" => ("string", &[("value", "bytes")]),
        "hash" => ("hash", &[("field", "bytes"), ("value", "bytes")]),
        "list" => ("list", &[("index", "integer"), ("value", "bytes")]),
        "set" => ("set", &[("member", "bytes")]),
        "sorted set" => ("zset", &[("member", "bytes"), ("score", "double")]),
        "stream" => ("stream", &[("id", "stream id"), ("fields", "field-value pairs")]),
        "json" => ("ReJSON-RL", &[("value", "JSON")]),
        _ => return None,
    })
}

impl RedisDetails {
    fn valid_for(&self, structure: &RelationStructure) -> bool {
        let Some((redis_type, columns)) = redis_columns(&structure.relation.kind) else { return false };
        self.redis_type == redis_type
            && self.encoding.as_deref().is_none_or(|encoding| short_text(encoding) && encoding.bytes().all(|byte| byte.is_ascii_graphic()))
            && self.ttl_ms.is_none_or(|ttl| ttl >= 0)
            && self.memory_bytes.is_none_or(|bytes| bytes > 0)
            && self.length.is_some() != (redis_type == "ReJSON-RL")
            && self.length.is_none_or(|length| length >= 0)
            && structure.columns.len() == columns.len()
            && structure.columns.iter().zip(columns).all(|(column, (name, data_type))| {
                column.name == *name && column.data_type == *data_type && !column.nullable && column.primary_key == 0 && column.default.is_none()
            })
            && structure.constraints.is_empty()
            && structure.indexes.is_empty()
            && structure.definition.is_none()
            && !(structure.columns_truncated || structure.constraints_truncated || structure.indexes_truncated)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClickHouseDetails {
    pub(crate) engine: String,
    #[serde(default)]
    pub(crate) engine_full: Option<StructureText>,
    #[serde(default)]
    pub(crate) sorting_key: Option<StructureText>,
    #[serde(default)]
    pub(crate) primary_key: Option<StructureText>,
    #[serde(default)]
    pub(crate) partition_key: Option<StructureText>,
    #[serde(default)]
    pub(crate) sampling_key: Option<StructureText>,
    pub(crate) codecs: Vec<ClickHouseCodec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClickHouseCodec {
    pub(crate) column: String,
    pub(crate) codec: StructureText,
}

impl ClickHouseDetails {
    fn valid_for(&self, structure: &RelationStructure) -> bool {
        let text = |value: &Option<StructureText>| value.as_ref().is_none_or(|value| value.fits(TEXT_BYTES) && !value.text.is_empty());
        let mut columns = HashSet::new();
        short_text(&self.engine)
            && self.engine.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && [&self.engine_full, &self.sorting_key, &self.primary_key, &self.partition_key, &self.sampling_key].into_iter().all(text)
            && self.codecs.len() <= structure.columns.len()
            && self.codecs.iter().all(|codec| {
                columns.insert(&codec.column)
                    && structure.columns.iter().any(|column| column.name == codec.column)
                    && codec.codec.fits(TEXT_BYTES)
                    && !codec.codec.text.is_empty()
            })
    }
}

/// An optional section read from any JSON value, or nothing when it does not parse.
fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(deserializer: D) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// The rows of a TimescaleDB section a report may list.
const TIMESCALE_ROWS: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Timescale {
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) source: Option<RemoteRelation>,
    #[serde(default)]
    pub(crate) materialized_only: Option<bool>,
    #[serde(default)]
    pub(crate) query: Option<StructureText>,
    pub(crate) dimensions: Vec<TimescaleDimension>,
    #[serde(default)]
    pub(crate) chunks: Option<u64>,
    #[serde(default)]
    pub(crate) total_bytes: Option<u64>,
    pub(crate) compression_enabled: bool,
    #[serde(default)]
    pub(crate) compression: Option<TimescaleCompression>,
    pub(crate) jobs: Vec<TimescaleJob>,
    pub(crate) jobs_truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimescaleDimension {
    pub(crate) column: String,
    pub(crate) data_type: String,
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) interval: Option<String>,
    #[serde(default)]
    pub(crate) partitions: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimescaleCompression {
    #[serde(default)]
    pub(crate) segment_by: Option<String>,
    #[serde(default)]
    pub(crate) order_by: Option<String>,
    #[serde(default)]
    pub(crate) compressed_chunks: Option<u64>,
    #[serde(default)]
    pub(crate) before_bytes: Option<u64>,
    #[serde(default)]
    pub(crate) after_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimescaleJob {
    pub(crate) id: u64,
    pub(crate) procedure: String,
    pub(crate) schedule_interval: String,
    pub(crate) scheduled: bool,
    #[serde(default)]
    pub(crate) config: Option<StructureText>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) last_run_status: Option<String>,
    #[serde(default)]
    pub(crate) last_success: Option<String>,
    #[serde(default)]
    pub(crate) next_start: Option<String>,
    #[serde(default)]
    pub(crate) failures: Option<u64>,
}

/// Short server text, such as an interval or a status: present, bounded and without NUL.
fn short_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= TEXT_BYTES && !text.contains('\0')
}

impl Timescale {
    fn valid_for(&self, engine: Engine, relation: &RemoteRelation) -> bool {
        let aggregate = match (relation.kind.as_str(), self.kind.as_str()) {
            ("table", "hypertable") => false,
            ("view", "continuous aggregate") => true,
            _ => return false,
        };
        engine == Engine::Postgres
            // A continuous aggregate reads a hypertable, or another continuous aggregate.
            && self.source.as_ref().is_some_and(|source| matches!(source.kind.as_str(), "table" | "view") && valid_relation(engine, source)) == aggregate
            && self.source.is_some() == aggregate
            && self.materialized_only.is_some() == aggregate
            && (aggregate || self.query.is_none())
            && self.query.as_ref().is_none_or(|query| query.fits(VIEW_BYTES) && !query.text.is_empty())
            && self.dimensions.len() <= TIMESCALE_ROWS
            && self.jobs.len() <= TIMESCALE_ROWS
            && self.compression.is_none() != self.compression_enabled
            && self.dimensions.iter().all(|dimension| {
                valid_identifier(&dimension.column)
                    && short_text(&dimension.data_type)
                    && match dimension.kind.as_str() {
                        "time" => dimension.interval.as_deref().is_some_and(short_text) && dimension.partitions.is_none(),
                        "space" => dimension.partitions.is_some_and(|partitions| partitions > 0) && dimension.interval.is_none(),
                        _ => false,
                    }
            })
            && self.compression.as_ref().is_none_or(|compression| {
                compression.segment_by.as_deref().is_none_or(short_text)
                    && compression.order_by.as_deref().is_none_or(short_text)
                    && compression.compressed_chunks.is_none_or(|compressed| self.chunks.is_none_or(|chunks| compressed <= chunks))
            })
            && self.jobs.iter().all(|job| {
                short_text(&job.procedure)
                    && short_text(&job.schedule_interval)
                    && job.config.as_ref().is_none_or(|config| config.fits(TEXT_BYTES))
                    && [&job.status, &job.last_run_status, &job.last_success, &job.next_start].into_iter().all(|text| text.as_deref().is_none_or(short_text))
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureColumn {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) nullable: bool,
    pub(crate) default: Option<StructureText>,
    pub(crate) primary_key: usize,
    pub(crate) identity: bool,
    pub(crate) generated: bool,
    /// A column rows read with `SELECT *` never include: a CockroachDB hidden column, such as the `rowid` key of a
    /// table created without a primary key, or a ClickHouse MATERIALIZED, ALIAS or EPHEMERAL column. Only CockroachDB
    /// and ClickHouse send it.
    #[serde(default)]
    pub(crate) hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureConstraint {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) definition: StructureText,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureIndexPart {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) method: String,
    pub(crate) position: usize,
    pub(crate) key_part: StructureText,
    pub(crate) details: String,
    pub(crate) predicate: Option<StructureText>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructureText {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

pub(crate) fn structure(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    cancellation: &QueryCancellation,
) -> Result<RelationStructure, ProbeError> {
    if !valid_relation(endpoint.engine, relation) {
        return Err(ProbeError::Rejected);
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply {
        structure: RelationStructure,
    }

    let reply: Reply = run(Request::new("relation-structure", &endpoint, &password, ca, Some(relation)), cancellation, RESPONSE_BYTES)?;
    let mut snapshot = reply.structure;
    if snapshot.timescale.as_ref().is_some_and(|timescale| !timescale.valid_for(endpoint.engine, relation)) {
        snapshot.timescale = None;
    }
    if snapshot.valid_for(endpoint.engine, relation) { Ok(snapshot) } else { Err(ProbeError::InvalidResponse) }
}

impl RelationStructure {
    pub(in super::super) fn sql_server_columns_complete(&self) -> bool {
        if self.relation.kind != "table"
            || self.columns_truncated
            || self.columns.is_empty()
            || self.columns.iter().any(|column| column.default.as_ref().is_some_and(|value| value.truncated))
        {
            return false;
        }
        let mut primary_key: Vec<_> = self.columns.iter().filter(|column| column.primary_key > 0).collect();
        primary_key.sort_unstable_by_key(|column| column.primary_key);
        primary_key.iter().enumerate().all(|(index, column)| column.primary_key == index + 1 && !column.nullable)
    }

    pub(crate) fn is_complete(&self) -> bool {
        !self.columns_truncated
            && !self.constraints_truncated
            && !self.indexes_truncated
            && self.columns.iter().all(|column| column.default.as_ref().is_none_or(|value| !value.truncated))
            && self.constraints.iter().all(|constraint| !constraint.definition.truncated)
            && self.indexes.iter().all(|part| !part.key_part.truncated && part.predicate.as_ref().is_none_or(|value| !value.truncated))
            && self.definition.as_ref().map_or_else(|| !matches!(self.relation.kind.as_str(), "view" | "materialized view"), |value| !value.truncated)
    }

    fn valid_for(&self, engine: Engine, relation: &RemoteRelation) -> bool {
        let kind = relation.kind.as_str();
        let view = matches!(kind, "view" | "materialized view");
        if !valid_relation(engine, relation)
            || &self.relation != relation
            || self.columns.len() > ROWS
            || self.constraints.len() > ROWS
            || self.indexes.len() > ROWS
            || (engine == Engine::SqlServer && self.columns.is_empty())
            // ClickHouse always describes its engine and keys, and no other engine has them.
            || self.clickhouse.is_some() != (engine == Engine::ClickHouse)
            || self.clickhouse.as_ref().is_some_and(|details| !details.valid_for(self))
            // Redis always describes its key, and no other engine sends that description.
            || self.redis.is_some() != (engine == Engine::Redis)
            || self.redis.as_ref().is_some_and(|details| !details.valid_for(self))
            // MongoDB always describes its collection, and no other engine sends that description.
            || self.mongodb.is_some() != (engine == Engine::MongoDb)
            || self.mongodb.as_ref().is_some_and(|details| !details.valid_for(self))
        {
            return false;
        }
        // A MongoDB collection or time series collection has indexes like a table.
        let indexed = matches!(kind, "table" | "materialized view") || engine == Engine::MongoDb && matches!(kind, "collection" | "time series");
        if (!matches!(kind, "table" | "foreign table") && (!self.constraints.is_empty() || self.constraints_truncated))
            || (!indexed && (!self.indexes.is_empty() || self.indexes_truncated))
            || (self.definition.is_some() && !view)
            // DuckDB keeps every view's SELECT, so a DuckDB report without one is not what the companion sends.
            || ((engine.speaks_postgres() || engine == Engine::DuckDb) && view && self.definition.is_none())
            || self.definition.as_ref().is_some_and(|value| !value.fits(VIEW_BYTES) || value.text.is_empty())
        {
            return false;
        }
        let mut names = HashSet::new();
        let mut pk = HashSet::new();
        self.columns.iter().all(|column| {
            valid_identifier_for_engine(engine, &column.name)
                && names.insert(&column.name)
                && (!column.hidden || matches!(engine, Engine::Cockroach | Engine::ClickHouse))
                && (if !engine.speaks_postgres() {
                    !column.data_type.is_empty() && column.data_type.len() <= TEXT_BYTES && !column.data_type.contains('\0')
                } else {
                    valid_identifier(&column.data_type)
                })
                && (column.primary_key == 0 || pk.insert(column.primary_key))
                && column.default.as_ref().is_none_or(|value| value.fits(TEXT_BYTES))
        }) && self.constraints.iter().all(|constraint| {
            valid_identifier_for_engine(engine, &constraint.name)
                && matches!(constraint.kind.as_str(), "Primary key" | "Unique" | "Foreign key" | "Check" | "Exclusion" | "Not null")
                && (engine != Engine::SqlServer || !matches!(constraint.kind.as_str(), "Exclusion" | "Not null"))
                // DuckDB has no exclusion constraints.
                && (engine != Engine::DuckDb || constraint.kind != "Exclusion")
                && constraint.definition.fits(TEXT_BYTES)
        }) && self.valid_indexes(engine)
    }

    fn valid_indexes(&self, engine: Engine) -> bool {
        let mut previous: Option<&StructureIndexPart> = None;
        let mut names = HashSet::new();
        for part in &self.indexes {
            if !valid_identifier_for_engine(engine, &part.name)
                || !valid_identifier(&part.method)
                || !matches!(part.kind.as_str(), "Primary" | "Exclusion" | "Unique" | "Index")
                || (engine == Engine::SqlServer && part.kind == "Exclusion")
                // DuckDB's indexes are ART indexes, plain or unique; its primary key is a constraint, not an index here.
                || (engine == Engine::DuckDb && (!matches!(part.kind.as_str(), "Index" | "Unique") || part.method != "ART"))
                || !part.key_part.fits(TEXT_BYTES)
                || part.predicate.as_ref().is_some_and(|value| !value.fits(TEXT_BYTES) || value.text.is_empty())
                || part.details.split(", ").any(|detail| detail == "Partial") != part.predicate.is_some()
                || part.details.len() > TEXT_BYTES
                || part.details.contains('\0')
            {
                return false;
            }
            if let Some(prev) = previous.filter(|prev| prev.name == part.name) {
                if prev.position.checked_add(1) != Some(part.position)
                    || prev.kind != part.kind
                    || prev.method != part.method
                    || prev.predicate != part.predicate
                {
                    return false;
                }
            } else if part.position != 1 || !names.insert(&part.name) {
                return false;
            }
            previous = Some(part);
        }
        true
    }
}

impl StructureText {
    fn fits(&self, bytes: usize) -> bool {
        self.text.len() <= bytes && !self.text.contains('\0')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replies of the real companion for DuckDB: a table with a generated column, NOT NULL, primary key, unique and check
    /// constraints and a two-part ART index with an expression; a view with its definition; a table with a composite
    /// primary key and a foreign key; a table with non-ASCII names. No engine section.
    #[test]
    fn duckdb_structures_pass_the_app_checks() {
        use super::super::duckdb::captured;
        #[derive(Deserialize)]
        struct Reply {
            structure: RelationStructure,
        }
        let parse = |reply: &str| serde_json::from_str::<Reply>(reply).unwrap().structure;
        for (reply, kind) in [
            (captured::STRUCTURE_ITEMS, "table"),
            (captured::STRUCTURE_VIEW, "view"),
            (captured::STRUCTURE_ORDERS, "table"),
            (captured::STRUCTURE_UNICODE, "table"),
        ] {
            let structure = parse(reply);
            let relation = structure.relation.clone();
            assert_eq!(relation.kind, kind);
            assert!(structure.valid_for(Engine::DuckDb, &relation), "{}", relation.name);
            assert!(structure.is_complete(), "{}", relation.name);
            assert!(structure.clickhouse.is_none() && structure.timescale.is_none());
        }
        let items = parse(captured::STRUCTURE_ITEMS);
        let types: Vec<_> = items.columns.iter().map(|column| column.data_type.as_str()).collect();
        assert_eq!(types, ["INTEGER", "VARCHAR", "DECIMAL(10,2)", "INTEGER"]);
        assert!(items.columns.iter().any(|column| column.name == "twice" && column.generated));
        assert_eq!(items.indexes.iter().map(|part| part.position).collect::<Vec<_>>(), [1, 2]);
        // A composite primary key keeps its key order apart from the column order, and a foreign key is reported.
        let orders = parse(captured::STRUCTURE_ORDERS);
        let keys: Vec<_> = orders.columns.iter().map(|column| (column.name.as_str(), column.primary_key)).collect();
        assert_eq!(keys, [("id", 2), ("item_id", 1)]);
        let foreign = orders.constraints.iter().find(|constraint| constraint.kind == "Foreign key").expect("foreign key");
        assert_eq!(foreign.definition.text, "FOREIGN KEY (item_id) REFERENCES items(id)");
        // Names outside ASCII stay as stored.
        let unicode = parse(captured::STRUCTURE_UNICODE);
        assert_eq!((unicode.relation.schema.as_str(), unicode.relation.name.as_str()), ("şema", "Ürün"));
        assert_eq!(unicode.columns[0].name, "Adı");
        let relation = items.relation.clone();
        // DuckDB's report never carries ClickHouse's section, hidden columns, exclusion constraints, or indexes other
        // than plain or unique ART indexes; a view always has its definition.
        let mut changed = items.clone();
        changed.clickhouse = parse_clickhouse_details();
        assert!(!changed.valid_for(Engine::DuckDb, &relation));
        let mut changed = items.clone();
        changed.columns[1].hidden = true;
        assert!(!changed.valid_for(Engine::DuckDb, &relation));
        let mut changed = items.clone();
        changed.constraints[2].kind = "Exclusion".into();
        assert!(!changed.valid_for(Engine::DuckDb, &relation));
        let mut changed = items.clone();
        changed.indexes[0].method = "btree".into();
        assert!(!changed.valid_for(Engine::DuckDb, &relation));
        let mut changed = items.clone();
        changed.indexes[0].kind = "Primary".into();
        assert!(!changed.valid_for(Engine::DuckDb, &relation));
        let mut view = parse(captured::STRUCTURE_VIEW);
        view.definition = None;
        assert!(!view.valid_for(Engine::DuckDb, &view.relation.clone()));
    }

    /// The real companion's report of a Redis hash passes; a report for another type, without Redis's section, with
    /// other columns, or from another engine does not.
    #[test]
    fn real_redis_structures_pass_the_app_checks() {
        use super::super::redis::captured;
        #[derive(Deserialize)]
        struct Reply {
            structure: RelationStructure,
        }
        let structure = serde_json::from_str::<Reply>(captured::STRUCTURE_HASH).unwrap().structure;
        let relation = RemoteRelation { schema: "0".into(), name: "user:1".into(), kind: "hash".into() };
        assert!(structure.valid_for(Engine::Redis, &relation));
        let details = structure.redis.as_ref().unwrap();
        assert_eq!((details.redis_type.as_str(), details.encoding.as_deref(), details.length, details.ttl_ms), ("hash", Some("listpack"), Some(2), None));
        assert!(!structure.valid_for(Engine::ClickHouse, &relation));
        let list = RemoteRelation { kind: "list".into(), ..relation.clone() };
        let mut changed = structure.clone();
        changed.relation = list.clone();
        assert!(!changed.valid_for(Engine::Redis, &list), "a hash's description is not a list's");
        let mut changed = structure.clone();
        changed.redis = None;
        assert!(!changed.valid_for(Engine::Redis, &relation));
        let mut changed = structure.clone();
        changed.columns[1].name = "other".into();
        assert!(!changed.valid_for(Engine::Redis, &relation));
        let mut changed = structure.clone();
        changed.redis.as_mut().unwrap().ttl_ms = Some(-1);
        assert!(!changed.valid_for(Engine::Redis, &relation));
        let mut changed = structure.clone();
        changed.redis.as_mut().unwrap().length = None;
        assert!(!changed.valid_for(Engine::Redis, &relation), "only a JSON document has no length");
        // A key that expires, and a login that may not read the encoding or memory, still describe it.
        let mut changed = structure;
        let details = changed.redis.as_mut().unwrap();
        (details.ttl_ms, details.encoding, details.memory_bytes) = (Some(3_600_000), None, None);
        assert!(changed.valid_for(Engine::Redis, &relation));
    }

    /// The real companion's reports of MongoDB collections pass: heterogeneous fields with their types, indexes, a
    /// view and its pipeline, a time series and a capped collection, a validated empty collection. A report without
    /// MongoDB's section, from another engine, or whose fields and columns disagree does not.
    #[test]
    fn real_mongodb_structures_pass_the_app_checks() {
        use super::super::mongodb::captured;
        #[derive(Deserialize)]
        struct Reply {
            structure: RelationStructure,
        }
        let parse = |text: &str| serde_json::from_str::<Reply>(text).unwrap().structure;
        let people = parse(captured::STRUCTURE_PEOPLE);
        let relation = people.relation.clone();
        assert!(people.valid_for(Engine::MongoDb, &relation));
        let details = people.mongodb.as_ref().unwrap();
        assert_eq!((details.collection_type.as_str(), details.estimated_count, details.sampled), ("collection", Some(4), 4));
        let age = details.fields.iter().find(|field| field.name == "age").unwrap();
        assert_eq!(age.types.iter().map(|entry| (entry.name.as_str(), entry.count)).collect::<Vec<_>>(), [("int", 2), ("null", 1)]);
        assert!(people.indexes.iter().any(|part| part.name == "email_1" && part.kind == "Unique" && part.details == "sparse"));
        assert!(!people.valid_for(Engine::Postgres, &relation));
        for (text, kind) in [
            (captured::STRUCTURE_VIEW, "view"),
            (captured::STRUCTURE_METRICS, "time series"),
            (captured::STRUCTURE_LOG, "collection"),
            (captured::STRUCTURE_VALIDATED, "collection"),
        ] {
            let structure = parse(text);
            assert_eq!(structure.relation.kind, kind);
            assert!(structure.valid_for(Engine::MongoDb, &structure.relation.clone()), "{text}");
        }
        assert_eq!(parse(captured::STRUCTURE_LOG).mongodb.unwrap().capped, Some(MongoCapped { size: 65536, max: Some(100) }));
        let view = parse(captured::STRUCTURE_VIEW);
        assert_eq!(view.mongodb.as_ref().unwrap().view_on.as_deref(), Some("people"));
        let mut changed = people.clone();
        changed.mongodb = None;
        assert!(!changed.valid_for(Engine::MongoDb, &relation));
        let mut changed = people.clone();
        changed.columns[1].name = "other".into();
        assert!(!changed.valid_for(Engine::MongoDb, &relation), "columns are the sampled fields");
        let mut changed = people.clone();
        changed.mongodb.as_mut().unwrap().fields[2].count = 9;
        assert!(!changed.valid_for(Engine::MongoDb, &relation), "a field is in at most every sampled document");
        let mut changed = people.clone();
        changed.mongodb.as_mut().unwrap().estimated_count = None;
        assert!(!changed.valid_for(Engine::MongoDb, &relation));
        let mut changed = people.clone();
        changed.indexes[0].kind = "Primary".into();
        assert!(!changed.valid_for(Engine::MongoDb, &relation));
        let mut changed = people;
        changed.mongodb.as_mut().unwrap().view_on = Some("people".into());
        assert!(!changed.valid_for(Engine::MongoDb, &relation), "only a view has a source");
        let mut changed = view.clone();
        changed.indexes = parse(captured::STRUCTURE_LOG).indexes;
        assert!(!changed.valid_for(Engine::MongoDb, &view.relation), "a view has no indexes of its own");
        let mut changed = view;
        changed.relation.kind = "collection".into();
        assert!(!changed.valid_for(Engine::MongoDb, &changed.relation.clone()), "a view's description is not a collection's");
    }

    fn parse_clickhouse_details() -> Option<ClickHouseDetails> {
        Some(serde_json::from_str(r#"{"engine":"MergeTree","codecs":[]}"#).unwrap())
    }

    /// Replies of the real companion against ClickHouse 25.8: a MergeTree table with MATERIALIZED and ALIAS columns, a
    /// partition key, a codec and a data-skipping index; a table without a sorting key; a view, a materialized view
    /// and a dictionary.
    #[test]
    fn real_clickhouse_structures_pass_the_app_checks() {
        use super::super::clickhouse::captured;
        #[derive(Deserialize)]
        struct Reply {
            structure: RelationStructure,
        }
        for (reply, kind, engine) in [
            (captured::STRUCTURE_ITEMS, "table", "MergeTree"),
            (captured::STRUCTURE_HEAP, "table", "MergeTree"),
            (captured::STRUCTURE_VIEW, "view", "View"),
            (captured::STRUCTURE_MV, "materialized view", "MaterializedView"),
            (captured::STRUCTURE_DICTIONARY, "dictionary", "Dictionary"),
        ] {
            let structure = serde_json::from_str::<Reply>(reply).unwrap().structure;
            let relation = structure.relation.clone();
            assert_eq!(relation.kind, kind);
            assert!(structure.valid_for(Engine::ClickHouse, &relation), "{}", relation.name);
            assert_eq!(structure.clickhouse.as_ref().map(|details| details.engine.as_str()), Some(engine));
            assert!(structure.is_complete(), "{}", relation.name);
            // ClickHouse's section is its alone, and it always comes with ClickHouse's reports.
            assert!(!structure.valid_for(Engine::Mysql, &relation), "{}", relation.name);
            let mut without = structure.clone();
            without.clickhouse = None;
            assert!(!without.valid_for(Engine::ClickHouse, &relation), "{}", relation.name);
        }
        let items = serde_json::from_str::<Reply>(captured::STRUCTURE_ITEMS).unwrap().structure;
        let hidden: Vec<_> = items.columns.iter().filter(|column| column.hidden).map(|column| column.name.as_str()).collect();
        assert_eq!(hidden, ["twice", "next"]);
        let details = items.clickhouse.clone().unwrap();
        assert_eq!(details.partition_key.map(|key| key.text).as_deref(), Some("toYYYYMM(day)"));
        assert_eq!(details.codecs.len(), 1);
        // A codec for a column the report does not list is refused.
        let mut stray = items.clone();
        stray.clickhouse.as_mut().unwrap().codecs[0].column = "missing".into();
        assert!(!stray.valid_for(Engine::ClickHouse, &items.relation));
    }

    /// Replies of the real companion against CockroachDB v25.4: a generated column with prefix and inverted indexes, a
    /// table keyed by its hidden `rowid`, and a materialized view.
    #[test]
    fn real_cockroach_structures_pass_the_app_checks() {
        #[derive(Deserialize)]
        struct Reply {
            structure: RelationStructure,
        }
        for (reply, kind, hidden) in [
            (super::super::cockroach::captured::STRUCTURE_ITEMS, "table", None),
            (super::super::cockroach::captured::STRUCTURE_NOPK, "table", Some("rowid")),
            (super::super::cockroach::captured::STRUCTURE_MV, "materialized view", Some("rowid")),
        ] {
            let structure = serde_json::from_str::<Reply>(reply).unwrap().structure;
            assert_eq!(structure.relation.kind, kind);
            let relation = structure.relation.clone();
            assert!(structure.valid_for(Engine::Cockroach, &relation), "{}", relation.name);
            assert_eq!(structure.columns.iter().find(|column| column.hidden).map(|column| column.name.as_str()), hidden);
            // Hidden columns are CockroachDB's alone.
            assert_eq!(structure.valid_for(Engine::Postgres, &relation), hidden.is_none(), "{}", relation.name);
        }
    }

    #[test]
    fn validates_exact_identity_and_distinguishes_clipped_metadata() {
        let relation = RemoteRelation { schema: "Test".into(), name: "Items".into(), kind: "table".into() };
        let structure = serde_json::json!({
            "relation": relation,
            "columns":[{"name":"id","data_type":"bigint","nullable":false,"primary_key":1,"identity":true,"generated":false}],
            "constraints":[], "indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false
        });
        let mut structure: RelationStructure = serde_json::from_value(structure).unwrap();
        assert!(structure.valid_for(Engine::Postgres, &relation));
        assert!(structure.is_complete());
        assert!(!structure.valid_for(Engine::Postgres, &RemoteRelation { name: "items".into(), ..relation.clone() }));
        structure.columns[0].default = Some(StructureText { text: "nextval(".into(), truncated: true });
        assert!(structure.valid_for(Engine::Postgres, &relation));
        assert!(!structure.is_complete());
        structure.columns.push(structure.columns[0].clone());
        assert!(!structure.valid_for(Engine::Postgres, &relation));
    }

    #[test]
    fn rejects_noncontiguous_index_parts() {
        let relation = RemoteRelation { schema: "Test".into(), name: "Items".into(), kind: "materialized view".into() };
        let structure = serde_json::json!({
            "relation": relation, "columns":[],"constraints":[],
            "indexes":[{"name":"test_index","kind":"Index","method":"btree","position":2,"key_part":{"text":"name","truncated":false},"details":"Ascending"}],
            "definition":{"text":"SELECT 'item' AS name;","truncated":false},"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false
        });
        assert!(!serde_json::from_value::<RelationStructure>(structure).unwrap().valid_for(Engine::Postgres, &relation));
    }

    #[test]
    fn mysql_can_report_view_columns_without_definition_permission() {
        let relation = RemoteRelation { schema: "Test".into(), name: "Items".into(), kind: "view".into() };
        let structure = serde_json::json!({
            "relation": relation,
            "columns":[{"name":"id","data_type":"bigint","nullable":false,"primary_key":0,"identity":false,"generated":false}],
            "constraints":[], "indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false
        });
        let structure: RelationStructure = serde_json::from_value(structure).unwrap();
        assert!(structure.valid_for(Engine::Mysql, &relation));
        assert!(!structure.valid_for(Engine::Postgres, &relation));
        assert!(!structure.is_complete());
    }

    #[test]
    fn sql_server_structure_accepts_visible_metadata_and_rejects_different_object() {
        let relation = RemoteRelation { schema: "Sales".into(), name: "Order]Items".into(), kind: "table".into() };
        let structure = serde_json::json!({
            "relation": relation,
            "columns":[
                {"name":"tenant","data_type":"int","nullable":false,"primary_key":1,"identity":false,"generated":false},
                {"name":"id","data_type":"bigint","nullable":false,"primary_key":2,"identity":true,"generated":false},
                {"name":"label","data_type":"nvarchar(80)","nullable":true,"primary_key":0,"identity":false,"generated":false}
            ],
            "constraints":[{"name":"PK_items","kind":"Primary key","definition":{"text":"PRIMARY KEY ([tenant], [id])","truncated":false}}],
            "indexes":[
                {"name":"PK_items","kind":"Primary","method":"CLUSTERED","position":1,"key_part":{"text":"[tenant]","truncated":false},"details":"Ascending"},
                {"name":"PK_items","kind":"Primary","method":"CLUSTERED","position":2,"key_part":{"text":"[id]","truncated":false},"details":"Ascending"}
            ],
            "columns_truncated":false,"constraints_truncated":true,"indexes_truncated":false
        });
        let mut structure: RelationStructure = serde_json::from_value(structure).unwrap();
        assert!(structure.valid_for(Engine::SqlServer, &relation));
        assert!(!structure.is_complete());
        assert!(structure.sql_server_columns_complete(), "incomplete non-column metadata does not affect a column comparison");
        structure.columns_truncated = true;
        assert!(!structure.sql_server_columns_complete());
        structure.columns_truncated = false;
        structure.columns[1].primary_key = 3;
        assert!(!structure.sql_server_columns_complete());
        structure.columns[1].primary_key = 2;
        structure.columns[1].nullable = true;
        assert!(!structure.sql_server_columns_complete());
        structure.columns[1].nullable = false;
        structure.columns[2].default = Some(StructureText { text: "clipped".into(), truncated: true });
        assert!(!structure.sql_server_columns_complete());
        structure.columns[2].default = None;
        assert!(structure.sql_server_columns_complete());
        assert!(!structure.valid_for(Engine::SqlServer, &RemoteRelation { schema: "sales".into(), ..relation.clone() }));
        structure.indexes[1].position = 3;
        assert!(!structure.valid_for(Engine::SqlServer, &relation));
    }

    fn timescale_report(relation: &RemoteRelation, timescale: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "relation": relation,
            "columns": [{"name":"ts","data_type":"timestamp with time zone","nullable":false,"primary_key":0,"identity":false,"generated":false}],
            "constraints": [], "indexes": [],
            "definition": (relation.kind == "view").then(|| serde_json::json!({"text": " SELECT ts FROM x;", "truncated": false})),
            "columns_truncated": false, "constraints_truncated": false, "indexes_truncated": false,
            "timescale": timescale,
        })
    }

    #[test]
    fn timescale_details_must_match_the_relation() {
        let table = RemoteRelation { schema: "public".into(), name: "metrics".into(), kind: "table".into() };
        let view = RemoteRelation { schema: "public".into(), name: "metrics_hourly".into(), kind: "view".into() };
        let hypertable = serde_json::json!({
            "kind": "hypertable",
            "dimensions": [
                {"column":"ts","data_type":"timestamp with time zone","kind":"time","interval":"1 day"},
                {"column":"device","data_type":"integer","kind":"space","partitions":4}
            ],
            "chunks": 12, "total_bytes": 450560, "compression_enabled": true,
            "compression": {"segment_by":"device","order_by":"ts DESC","compressed_chunks":6,"before_bytes":147456,"after_bytes":245760},
            "jobs": [{"id":1000,"procedure":"_timescaledb_functions.policy_retention","schedule_interval":"1 day","scheduled":true,
                "config":{"text":"{\"drop_after\": \"90 days\"}","truncated":false},"status":"Scheduled"}],
            "jobs_truncated": false
        });
        // The details, if they parse and fit the relation; the rest of the report stays valid either way.
        let parse = |relation: &RemoteRelation, timescale: &serde_json::Value| -> Option<RelationStructure> {
            let report: RelationStructure = serde_json::from_value(timescale_report(relation, timescale.clone())).unwrap();
            assert!(report.valid_for(Engine::Postgres, relation));
            report.timescale.as_ref().is_some_and(|details| details.valid_for(Engine::Postgres, relation)).then_some(report)
        };
        let report = parse(&table, &hypertable).unwrap();
        assert_eq!(report.timescale.as_ref().unwrap().compression.as_ref().unwrap().compressed_chunks, Some(6));
        let report: RelationStructure = serde_json::from_value(timescale_report(&table, hypertable.clone())).unwrap();
        assert!(!report.timescale.unwrap().valid_for(Engine::SqlServer, &table));
        assert!(parse(&view, &hypertable).is_none());
        let aggregate = serde_json::json!({
            "kind": "continuous aggregate", "source": {"schema":"public","name":"metrics","kind":"table"}, "materialized_only": true,
            "query": {"text":"SELECT public.time_bucket('01:00:00'::interval, ts) FROM public.metrics","truncated":false},
            "dimensions": [{"column":"bucket","data_type":"timestamp with time zone","kind":"time","interval":"10 days"}],
            "chunks": 1, "compression_enabled": false, "jobs": [], "jobs_truncated": false
        });
        assert!(parse(&view, &aggregate).is_some());
        assert!(parse(&table, &aggregate).is_none());
        let broken = |path: &[&str], value: serde_json::Value, base: &serde_json::Value| {
            let mut changed = base.clone();
            let mut target = &mut changed;
            for key in &path[..path.len() - 1] {
                target = match key.parse::<usize>() {
                    Ok(index) => &mut target[index],
                    Err(_) => &mut target[*key],
                };
            }
            target[*path.last().unwrap()] = value;
            changed
        };
        for changed in [
            broken(&["kind"], "chunk".into(), &hypertable),
            broken(&["compression_enabled"], false.into(), &hypertable),
            broken(&["dimensions", "0", "kind"], "range".into(), &hypertable),
            broken(&["dimensions", "1", "partitions"], 0.into(), &hypertable),
            broken(&["dimensions", "0", "column"], "".into(), &hypertable),
            broken(&["compression", "compressed_chunks"], 13.into(), &hypertable),
            broken(&["jobs", "0", "status"], "a\u{0}b".into(), &hypertable),
            broken(&["jobs", "0", "extra"], true.into(), &hypertable),
            broken(&["source"], serde_json::json!({"schema":"public","name":"metrics","kind":"table"}), &hypertable),
        ] {
            assert!(parse(&table, &changed).is_none(), "{changed}");
        }
        assert!(parse(&view, &broken(&["source", "kind"], "view".into(), &aggregate)).is_some(), "an aggregate on an aggregate");
        for changed in [
            broken(&["materialized_only"], serde_json::Value::Null, &aggregate),
            broken(&["source", "kind"], "materialized view".into(), &aggregate),
            broken(&["query", "text"], "".into(), &aggregate),
        ] {
            assert!(parse(&view, &changed).is_none(), "{changed}");
        }
    }

    #[test]
    fn sql_server_view_definition_can_be_unavailable() {
        let relation = RemoteRelation { schema: "Sales".into(), name: "OpenOrders".into(), kind: "view".into() };
        let mut structure = RelationStructure {
            relation: relation.clone(),
            columns: vec![StructureColumn {
                name: "id".into(),
                data_type: "int".into(),
                nullable: false,
                default: None,
                primary_key: 0,
                identity: false,
                generated: false,
                hidden: false,
            }],
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated: false,
            constraints_truncated: false,
            indexes_truncated: false,
            timescale: None,
            clickhouse: None,
            redis: None,
            mongodb: None,
        };
        assert!(structure.valid_for(Engine::SqlServer, &relation));
        assert!(!structure.is_complete());
        structure.definition = Some(StructureText { text: "CREATE VIEW Sales.OpenOrders AS SELECT id FROM Sales.Orders".into(), truncated: false });
        assert!(structure.valid_for(Engine::SqlServer, &relation));
        assert!(structure.is_complete());
    }
}
