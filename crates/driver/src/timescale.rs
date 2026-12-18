//! TimescaleDB details of a relation for its structure report: a hypertable's dimensions, chunks, size, compression
//! and jobs, and the same for a continuous aggregate with the hypertable it reads. The Go driver had none of this.
//!
//! Everything is read from the `timescaledb_information` views and the extension's functions, which keep their
//! columns across 2.x releases better than the internal catalog. Each part runs under its own savepoint: a view or
//! function the server lacks, or one the user may not call, leaves that part out instead of failing the report.

use serde::Serialize;

use crate::browse::Object;
use crate::schema::{SchemaError, boolean, execute, integer, rows, text};

/// The most dimensions and jobs a report lists.
const ROW_LIMIT: usize = 50;
/// The longest one TimescaleDB query may take, in milliseconds.
const PART_TIMEOUT_MS: u32 = 2000;
/// The longest job configuration, in bytes.
const CONFIG_BYTES: usize = 4096;

#[derive(Debug, Serialize)]
pub(crate) struct Timescale {
    /// `hypertable` or `continuous aggregate`.
    pub(crate) kind: &'static str,
    /// For a continuous aggregate, the hypertable it reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source: Option<Object>,
    /// For a continuous aggregate, whether it shows only materialized rows (no real-time aggregation).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) materialized_only: Option<bool>,
    /// For a continuous aggregate, its query as written. The view's own definition only selects from the
    /// materialization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) query: Option<crate::structure::Text>,
    pub(crate) dimensions: Vec<Dimension>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chunks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total_bytes: Option<i64>,
    pub(crate) compression_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compression: Option<Compression>,
    pub(crate) jobs: Vec<Job>,
    pub(crate) jobs_truncated: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct Dimension {
    pub(crate) column: String,
    pub(crate) data_type: String,
    /// `time` or `space`.
    pub(crate) kind: String,
    /// The chunk interval of a time dimension, as the server writes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) interval: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) partitions: Option<i64>,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Compression {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) segment_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) order_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compressed_chunks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) before_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) after_bytes: Option<i64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Job {
    pub(crate) id: i64,
    /// The job's procedure, such as `_timescaledb_functions.policy_retention`.
    pub(crate) procedure: String,
    pub(crate) schedule_interval: String,
    pub(crate) scheduled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config: Option<crate::structure::Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_run_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_success: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) failures: Option<i64>,
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The rows of `statement`, or `None` when the server refuses it; the transaction goes on either way.
async fn part(
    client: &tokio_postgres::Client,
    statement: &str,
    params: &[&str],
    limit: usize,
) -> Result<Option<(Vec<Vec<Option<String>>>, bool)>, SchemaError> {
    execute(client, "SAVEPOINT dataflect_timescale").await?;
    match rows(client, statement, params, limit).await {
        Ok(found) => {
            execute(client, "RELEASE SAVEPOINT dataflect_timescale").await?;
            Ok(Some(found))
        }
        Err(_) => {
            execute(client, "ROLLBACK TO SAVEPOINT dataflect_timescale").await?;
            Ok(None)
        }
    }
}

fn optional_integer(cell: &Option<String>) -> Result<Option<i64>, SchemaError> {
    cell.as_ref().map(|_| integer(cell)).transpose()
}

/// The TimescaleDB details of `object`, if the extension is in the database and the object is a hypertable (kind
/// `table`) or a continuous aggregate (kind `view`). Runs inside the structure report's read-only transaction.
pub(crate) async fn details(client: &tokio_postgres::Client, object: &Object) -> Result<Option<Timescale>, SchemaError> {
    if object.kind != "table" && object.kind != "view" {
        return Ok(None);
    }
    let (found, _) = rows(
        client,
        "SELECT n.nspname FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid=e.extnamespace WHERE e.extname='timescaledb'",
        &[],
        1,
    )
    .await?;
    let Some(row) = found.first() else { return Ok(None) };
    let functions = quote(&text(&row[0])?);
    // Sizes and compression statistics visit every chunk. A part that takes longer is left out, so a hypertable
    // with very many chunks still gets its structure within the operation's time. Only the report's transaction
    // sees this, and it ends right after.
    execute(client, &format!("SET LOCAL statement_timeout = {PART_TIMEOUT_MS}")).await?;
    let params = [object.schema.as_str(), object.name.as_str()];

    // Which hypertable holds the rows: the object itself, or a continuous aggregate's materialization.
    let mut query = None;
    let (kind, source, materialized_only, holder, compression_enabled) = if object.kind == "table" {
        let Some((found, _)) = part(
            client,
            "SELECT pg_catalog.to_jsonb(h)->>'compression_enabled' FROM timescaledb_information.hypertables h
			WHERE h.hypertable_schema=$1 AND h.hypertable_name=$2",
            &params,
            1,
        )
        .await?
        else {
            return Ok(None);
        };
        let Some(row) = found.first() else { return Ok(None) };
        let enabled = row[0].as_deref() == Some("true");
        ("hypertable", None, None, (object.schema.clone(), object.name.clone()), enabled)
    } else {
        let Some((found, _)) = part(
            client,
            "SELECT COALESCE(p.view_schema, a.hypertable_schema), COALESCE(p.view_name, a.hypertable_name),
				a.materialized_only, a.materialization_hypertable_schema, a.materialization_hypertable_name,
				pg_catalog.to_jsonb(a)->>'compression_enabled', pg_catalog.left(a.view_definition,16385),
				CASE WHEN p.view_name IS NULL THEN 'table' ELSE 'view' END
			FROM timescaledb_information.continuous_aggregates a
			LEFT JOIN timescaledb_information.continuous_aggregates p
				ON p.materialization_hypertable_schema=a.hypertable_schema AND p.materialization_hypertable_name=a.hypertable_name
			WHERE a.view_schema=$1 AND a.view_name=$2",
            &params,
            1,
        )
        .await?
        else {
            return Ok(None);
        };
        let Some(row) = found.first() else { return Ok(None) };
        // A continuous aggregate on another one reads that one's materialization; name the aggregate instead.
        let source = Object { schema: text(&row[0])?, name: text(&row[1])?, kind: text(&row[7])? };
        let enabled = row[5].as_deref() == Some("true");
        query = row[6].clone().map(|body| crate::structure::clip(body.trim().to_owned(), crate::structure::VIEW_BYTES));
        ("continuous aggregate", Some(source), Some(boolean(&row[2])?), (text(&row[3])?, text(&row[4])?), enabled)
    };
    let holder_params = [holder.0.as_str(), holder.1.as_str()];
    let mut report = Timescale {
        kind,
        source,
        materialized_only,
        query,
        dimensions: Vec::new(),
        chunks: None,
        total_bytes: None,
        compression_enabled,
        compression: None,
        jobs: Vec::new(),
        jobs_truncated: false,
    };

    if let Some((found, _)) = part(
        client,
        "SELECT d.column_name, d.column_type::text, pg_catalog.lower(d.dimension_type),
			COALESCE(d.time_interval::text, d.integer_interval::text), d.num_partitions
		FROM timescaledb_information.dimensions d WHERE d.hypertable_schema=$1 AND d.hypertable_name=$2
		ORDER BY d.dimension_number",
        &holder_params,
        ROW_LIMIT,
    )
    .await?
    {
        for row in &found {
            let (interval, partitions) = (row[3].clone().filter(|interval| !interval.is_empty()), optional_integer(&row[4])?);
            // Only the shapes the app knows: a later TimescaleDB with another kind of dimension leaves it out rather
            // than have the whole report refused.
            let known = match row[2].as_deref() {
                Some("time") => interval.is_some(),
                Some("space") => partitions.is_some_and(|partitions| partitions > 0),
                _ => false,
            };
            if !known {
                continue;
            }
            let kind = text(&row[2])?;
            report.dimensions.push(Dimension {
                column: text(&row[0])?,
                data_type: text(&row[1])?,
                interval: if kind == "time" { interval } else { None },
                partitions: if kind == "space" { partitions } else { None },
                kind,
            });
        }
    }

    // `show_chunks` and `hypertable_size` take the object itself, also a continuous aggregate.
    let relation = "pg_catalog.format('%I.%I',$1::text,$2::text)::pg_catalog.regclass";
    let count = format!("SELECT pg_catalog.count(*) FROM {functions}.show_chunks({relation})");
    if let Some((found, _)) = part(client, &count, &params, 1).await?
        && let Some(row) = found.first()
    {
        report.chunks = optional_integer(&row[0])?;
    }
    let size = format!("SELECT {functions}.hypertable_size({relation})");
    if let Some((found, _)) = part(client, &size, &params, 1).await?
        && let Some(row) = found.first()
    {
        report.total_bytes = optional_integer(&row[0])?;
    }

    if compression_enabled {
        let mut compression = Compression::default();
        let holder_relation = relation;
        if let Some((found, _)) = part(
            client,
            &format!(
                "SELECT s.segmentby, s.orderby FROM timescaledb_information.hypertable_compression_settings s
				WHERE s.hypertable={holder_relation}"
            ),
            &holder_params,
            1,
        )
        .await?
            && let Some(row) = found.first()
        {
            compression.segment_by = row[0].clone().filter(|value| !value.is_empty());
            compression.order_by = row[1].clone().filter(|value| !value.is_empty());
        }
        if let Some((found, _)) = part(
            client,
            &format!(
                "SELECT s.number_compressed_chunks, s.before_compression_total_bytes, s.after_compression_total_bytes
				FROM {functions}.hypertable_compression_stats({holder_relation}) s"
            ),
            &holder_params,
            1,
        )
        .await?
            && let Some(row) = found.first()
        {
            compression.compressed_chunks = optional_integer(&row[0])?;
            compression.before_bytes = optional_integer(&row[1])?;
            compression.after_bytes = optional_integer(&row[2])?;
        }
        report.compression = Some(compression);
    }

    // Jobs name the continuous aggregate itself, not its materialization.
    if let Some((found, more)) = part(
        client,
        "SELECT j.job_id, j.proc_schema||'.'||j.proc_name, j.schedule_interval::text, j.scheduled, j.config::text,
			s.job_status, s.last_run_status, s.last_successful_finish::text, s.next_start::text, s.total_failures
		FROM timescaledb_information.jobs j
		LEFT JOIN timescaledb_information.job_stats s ON s.job_id=j.job_id
		WHERE j.hypertable_schema=$1 AND j.hypertable_name=$2 ORDER BY j.job_id",
        &params,
        ROW_LIMIT,
    )
    .await?
    {
        for row in &found {
            report.jobs.push(Job {
                id: integer(&row[0])?,
                procedure: text(&row[1])?,
                schedule_interval: text(&row[2])?,
                scheduled: boolean(&row[3])?,
                config: row[4].clone().map(|config| crate::structure::clip(config, CONFIG_BYTES)),
                status: row[5].clone(),
                last_run_status: row[6].clone(),
                last_success: row[7].clone(),
                next_start: row[8].clone(),
                failures: optional_integer(&row[9])?,
            });
        }
        report.jobs_truncated = more;
    }
    Ok(Some(report))
}

/// The hypertable settings of a schema snapshot, as `(table, facet, definition)`: each dimension (its kind, column
/// type and chunk interval or partition count, in order) and the compression settings. They then compare like any
/// other definition, so two namespaces whose hypertables differ only in chunk interval or compression do not look
/// the same. A part the server refuses is left out.
pub(crate) async fn schema_facets(client: &tokio_postgres::Client, schema: &str) -> Result<Vec<(String, String, String)>, SchemaError> {
    let mut facets = Vec::new();
    if let Some((found, _)) = part(
        client,
        "SELECT d.hypertable_name, d.column_name, d.dimension_number::text, pg_catalog.lower(d.dimension_type), d.column_type::text,
			COALESCE(d.time_interval::text, d.integer_interval::text), d.num_partitions::text
		FROM timescaledb_information.dimensions d WHERE d.hypertable_schema=$1 ORDER BY 1, d.dimension_number",
        &[schema],
        crate::schema::RECORD_LIMIT,
    )
    .await?
    {
        for row in &found {
            let field = |index: usize| row[index].as_deref().unwrap_or("");
            let definition = format!("{} {} {} interval {} partitions {}", field(2), field(3), field(4), field(5), field(6));
            facets.push((text(&row[0])?, format!("timescale dimension {}", text(&row[1])?), definition));
        }
    }
    if let Some((found, _)) = part(
        client,
        "SELECT h.hypertable_name, pg_catalog.to_jsonb(h)->>'compression_enabled', s.segmentby, s.orderby
		FROM timescaledb_information.hypertables h
		LEFT JOIN timescaledb_information.hypertable_compression_settings s
			ON s.hypertable=pg_catalog.format('%I.%I', h.hypertable_schema, h.hypertable_name)::pg_catalog.regclass
		WHERE h.hypertable_schema=$1 ORDER BY 1",
        &[schema],
        crate::schema::RECORD_LIMIT,
    )
    .await?
    {
        for row in &found {
            let definition = if row[1].as_deref() == Some("true") {
                format!("on segment by {} order by {}", row[2].as_deref().unwrap_or(""), row[3].as_deref().unwrap_or(""))
            } else {
                "off".to_owned()
            };
            facets.push((text(&row[0])?, "timescale compression".to_owned(), definition));
        }
    }
    Ok(facets)
}
