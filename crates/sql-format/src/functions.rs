//! Built-in SQL function completion shared by the SQL editors.

use crate::Engine;

const COMMON_FUNCTIONS: &[(&str, &str)] = &[
    ("ABS", "number"),
    ("AVG", "expression"),
    ("CAST", "value AS type"),
    ("COALESCE", "value, fallback"),
    ("COUNT", "expression"),
    ("LENGTH", "text"),
    ("LOWER", "text"),
    ("LTRIM", "text"),
    ("MAX", "expression"),
    ("MIN", "expression"),
    ("NULLIF", "value, other"),
    ("REPLACE", "text, from, to"),
    ("ROUND", "number"),
    ("RTRIM", "text"),
    ("SUBSTR", "text, start, length"),
    ("SUM", "expression"),
    ("TRIM", "text"),
    ("UPPER", "text"),
];

const POSTGRES_FUNCTIONS: &[(&str, &str)] = &[
    ("ARRAY_AGG", "value"),
    ("DATE_PART", "field, source"),
    ("DATE_TRUNC", "precision, timestamp"),
    ("EXTRACT", "field FROM source"),
    ("GENERATE_SERIES", "start, stop, step"),
    ("JSONB_ARRAY_LENGTH", "value"),
    ("JSONB_BUILD_OBJECT", "key, value"),
    ("JSONB_EXTRACT_PATH_TEXT", "value, key"),
    ("NOW", ""),
    ("STRING_AGG", "value, delimiter"),
    ("TO_CHAR", "value, format"),
    ("TO_DATE", "text, format"),
    ("TO_TIMESTAMP", "text, format"),
];

const SQLITE_FUNCTIONS: &[(&str, &str)] = &[
    ("DATE", "time_value"),
    ("DATETIME", "time_value"),
    ("GROUP_CONCAT", "value, separator"),
    ("HEX", "value"),
    ("IFNULL", "value, fallback"),
    ("INSTR", "text, search"),
    ("JULIANDAY", "time_value"),
    ("STRFTIME", "format, time_value"),
    ("TIME", "time_value"),
    ("TOTAL", "expression"),
    ("TYPEOF", "value"),
    ("UNIXEPOCH", "time_value"),
];

const MYSQL_FUNCTIONS: &[(&str, &str)] = &[
    ("CONCAT", "text, other"),
    ("DATE", "value"),
    ("DATE_ADD", "date, INTERVAL amount unit"),
    ("DATE_FORMAT", "date, format"),
    ("DATE_SUB", "date, INTERVAL amount unit"),
    ("DATEDIFF", "first_date, second_date"),
    ("EXTRACT", "unit FROM date"),
    ("GROUP_CONCAT", "value SEPARATOR separator"),
    ("IFNULL", "value, fallback"),
    ("JSON_EXTRACT", "value, path"),
    ("JSON_LENGTH", "value"),
    ("JSON_UNQUOTE", "value"),
    ("NOW", ""),
    ("STR_TO_DATE", "text, format"),
    ("TIMESTAMPDIFF", "unit, start, end"),
];

/// TimescaleDB's own functions, offered for PostgreSQL only when the extension is in the database. Procedures, which
/// are called with `CALL`, are left out.
const TIMESCALE_FUNCTIONS: &[(&str, &str)] = &[
    ("TIME_BUCKET", "bucket_width, ts"),
    ("TIME_BUCKET_GAPFILL", "bucket_width, ts"),
    ("LOCF", "value"),
    ("INTERPOLATE", "value"),
    ("FIRST", "value, time"),
    ("LAST", "value, time"),
    ("HISTOGRAM", "value, min, max, buckets"),
    ("APPROXIMATE_ROW_COUNT", "relation"),
    ("CREATE_HYPERTABLE", "relation, dimension"),
    ("BY_RANGE", "column_name, partition_interval"),
    ("BY_HASH", "column_name, number_partitions"),
    ("SET_CHUNK_TIME_INTERVAL", "hypertable, chunk_time_interval"),
    ("SHOW_CHUNKS", "relation"),
    ("DROP_CHUNKS", "relation, older_than"),
    ("COMPRESS_CHUNK", "chunk"),
    ("DECOMPRESS_CHUNK", "chunk"),
    ("HYPERTABLE_SIZE", "hypertable"),
    ("HYPERTABLE_DETAILED_SIZE", "hypertable"),
    ("CHUNKS_DETAILED_SIZE", "hypertable"),
    ("ADD_RETENTION_POLICY", "relation, drop_after"),
    ("ADD_COMPRESSION_POLICY", "hypertable, compress_after"),
    ("ADD_CONTINUOUS_AGGREGATE_POLICY", "continuous_aggregate, start_offset, end_offset, schedule_interval"),
];

/// TimescaleDB's function candidates in editor order, for a PostgreSQL database with the extension.
pub fn timescale_function_candidates() -> impl Iterator<Item = (String, String)> {
    candidates(TIMESCALE_FUNCTIONS)
}

/// Return the common SQL function candidates in editor display order.
/// Each pair contains the signature label followed by the inserted name.
pub fn common_function_candidates() -> impl Iterator<Item = (String, String)> {
    candidates(COMMON_FUNCTIONS)
}

/// Return common and dialect-specific SQL function candidates in editor order.
/// Each pair contains the signature label followed by the inserted name.
pub fn builtin_function_candidates(engine: Engine) -> impl Iterator<Item = (String, String)> {
    let dialect = match engine {
        Engine::Postgres => POSTGRES_FUNCTIONS,
        Engine::Sqlite => SQLITE_FUNCTIONS,
        Engine::Mysql => MYSQL_FUNCTIONS,
        Engine::SqlServer => &[],
    };
    let common = if engine == Engine::SqlServer { &[] } else { COMMON_FUNCTIONS };
    candidates(common).chain(candidates(dialect))
}

fn candidates(functions: &[(&str, &str)]) -> impl Iterator<Item = (String, String)> {
    functions.iter().map(|(name, args)| (format!("{name}({args})"), (*name).to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_common_order_and_exact_dialect_labels_and_insertions() {
        let common: Vec<_> = common_function_candidates().collect();
        assert_eq!(common.first(), Some(&("ABS(number)".into(), "ABS".into())));
        assert_eq!(common.last(), Some(&("UPPER(text)".into(), "UPPER".into())));

        for (engine, first, required, excluded) in [
            (Engine::Postgres, ("ARRAY_AGG(value)", "ARRAY_AGG"), ("NOW()", "NOW"), "JSON_EXTRACT"),
            (Engine::Sqlite, ("DATE(time_value)", "DATE"), ("STRFTIME(format, time_value)", "STRFTIME"), "NOW"),
            (Engine::Mysql, ("CONCAT(text, other)", "CONCAT"), ("GROUP_CONCAT(value SEPARATOR separator)", "GROUP_CONCAT"), "DATE_TRUNC"),
        ] {
            let builtin: Vec<_> = builtin_function_candidates(engine).collect();
            assert!(builtin.starts_with(&common));
            assert_eq!(builtin.get(common.len()), Some(&(first.0.into(), first.1.into())));
            assert!(builtin.contains(&(required.0.into(), required.1.into())));
            assert!(!builtin.iter().any(|(_, insertion)| insertion == excluded));
        }
    }
}
