//! CockroachDB, read through the PostgreSQL wire protocol and session code (`postgres.rs`).
//!
//! CockroachDB answers most of `pg_catalog`, but not all of it, and has catalog objects of its own: the
//! `crdb_internal` schema, hidden columns (the `rowid` key of a table created without a primary key) and index
//! methods named `prefix` and `inverted`. The operations admitted for CockroachDB (see `request.rs`) use the SQL here
//! where the PostgreSQL text does not run or would answer wrongly; everything else they share with PostgreSQL was
//! checked against a live CockroachDB server (`tests/live_cockroach.rs`).

use crate::issue::Issue;
use crate::source::Source;

/// The ParameterStatus every CockroachDB server sends at login, with its full version text, such as
/// `CockroachDB CCL v25.4.24 (aarch64-unknown-linux-gnu, ...)`. PostgreSQL never sends it, so it tells the two apart
/// without an extra round trip.
pub(crate) const VERSION_PARAMETER: &str = "crdb_version";

/// The CockroachDB releases the driver was verified against: every v25 release. Older releases lack catalog
/// behavior the SQL here relies on and newer ones may change it, so both are refused until verified.
const SUPPORTED_MAJOR: u32 = 25;

/// Check that the server is the engine the connection names, from the login's `crdb_version` parameter: a
/// CockroachDB profile needs a supported CockroachDB server, and any other PostgreSQL-protocol profile must not
/// reach CockroachDB, whose catalog and write semantics the PostgreSQL code was not verified against.
pub(crate) fn check_server(source: &Source, version: Option<&str>) -> Result<(), Issue> {
    match (source.is_cockroach(), version) {
        (true, Some(version)) => supported(version).then_some(()).ok_or(Issue::UnsupportedServerVersion),
        (false, None) => Ok(()),
        _ => Err(Issue::EngineMismatch),
    }
}

/// Whether the version text names a supported CockroachDB release.
fn supported(version: &str) -> bool {
    release(version).is_some_and(|(major, _, _)| major == SUPPORTED_MAJOR)
}

/// The release in a `crdb_version` text: the first word after `CockroachDB` that reads `v<major>.<minor>.<patch>`,
/// with an optional pre-release suffix such as `-beta.1`.
fn release(version: &str) -> Option<(u32, u32, u32)> {
    let rest = version.strip_prefix("CockroachDB ")?;
    rest.split_whitespace().find_map(|word| {
        let digits = word.strip_prefix('v')?;
        let core = digits.split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let number = |part: Option<&str>| part.filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))?.parse().ok();
        let release = (number(parts.next())?, number(parts.next())?, number(parts.next())?);
        parts.next().is_none().then_some(release)
    })
}

/// Schemas CockroachDB keeps for itself beyond those PostgreSQL has: `crdb_internal` holds hundreds of virtual
/// tables about the cluster, which are no part of the user's data. (`pg_extension` and `information_schema` are
/// already left out by the PostgreSQL filters.)
pub(crate) const INTERNAL_SCHEMAS: &str = "n.nspname <> 'crdb_internal'";

/// The object list (`objectListSource`) without CockroachDB's internal schema.
pub(crate) fn object_list_source() -> String {
    format!("{} AND {INTERNAL_SCHEMAS}", crate::catalog_sql::OBJECT_LIST_SOURCE)
}

/// `listColumns` for CockroachDB: the columns of a relation, in order, with each one's position in the primary key or
/// 0, and whether it is hidden. A `SELECT *` leaves hidden columns out, so the grid never shows, filters or searches
/// them; a table created without a primary key still pages in the order of its hidden `rowid` key. CockroachDB's
/// `pg_get_serial_sequence` fails on a view ("is not a table") instead of returning NULL, so only tables ask it.
pub(crate) const COLUMNS: &str = "SELECT a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod),
			CASE WHEN a.attnotnull THEN 'No' ELSE 'Yes' END, pg_catalog.pg_get_expr(d.adbin,d.adrelid),
			COALESCE(CASE WHEN array_position(i.indkey::INT2[],a.attnum)-array_lower(i.indkey::INT2[],1)<i.indnkeyatts
			  THEN array_position(i.indkey::INT2[],a.attnum)-array_lower(i.indkey::INT2[],1)+1 END,0), a.attgenerated<>'' OR a.attidentity='a',
			a.attidentity<>'' OR (t.relkind='r' AND pg_catalog.pg_get_serial_sequence(pg_catalog.format('%I.%I',n.nspname,t.relname),a.attname) IS NOT NULL),
			pg_catalog.format_type(a.atttypid,-1), a.attishidden
			FROM pg_catalog.pg_attribute a
			JOIN pg_catalog.pg_class t ON a.attrelid=t.oid
			JOIN pg_catalog.pg_namespace n ON t.relnamespace=n.oid
			LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
			LEFT JOIN pg_catalog.pg_index i ON i.indrelid=t.oid AND i.indisprimary
			WHERE n.nspname=$1 AND t.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum";

/// The columns of a relation for its structure, hidden ones included and marked: the primary key of a table created
/// without one is its hidden `rowid`, and the constraints and indexes name it.
pub(crate) const STRUCTURE_COLUMNS: &str = r###"SELECT a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod), NOT a.attnotnull,
    pg_catalog.left(pg_catalog.pg_get_expr(d.adbin,d.adrelid),4097),
    COALESCE(CASE WHEN pg_catalog.array_position(i.indkey::INT2[],a.attnum)-pg_catalog.array_lower(i.indkey::INT2[],1)<i.indnkeyatts
       THEN pg_catalog.array_position(i.indkey::INT2[],a.attnum)-pg_catalog.array_lower(i.indkey::INT2[],1)+1 END,0),
    a.attidentity<>'', a.attgenerated<>'', a.attishidden
  FROM pg_catalog.pg_attribute a
  JOIN pg_catalog.pg_class c ON a.attrelid=c.oid
  JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
  LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
  LEFT JOIN pg_catalog.pg_index i ON i.indrelid=c.oid AND i.indisprimary
  WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped
  ORDER BY a.attnum LIMIT 201"###;

/// The constraints of a relation (`postgresConstraints`). CockroachDB does not parse the schema-qualified collation
/// `pg_catalog."C"`, only `"C"`.
pub(crate) const CONSTRAINTS: &str = r###"SELECT k.conname,
    CASE k.contype WHEN 'p' THEN 'Primary key' WHEN 'u' THEN 'Unique'
      WHEN 'f' THEN 'Foreign key' WHEN 'c' THEN 'Check'
      WHEN 'x' THEN 'Exclusion' WHEN 'n' THEN 'Not null' END,
    pg_catalog.left(pg_catalog.pg_get_constraintdef(k.oid),4097)
  FROM pg_catalog.pg_constraint AS k
  JOIN pg_catalog.pg_class AS c ON c.oid=k.conrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid=c.relnamespace
  WHERE k.contype IN ('p','u','f','c','x','n') AND n.nspname=$1 AND c.relname=$2
  ORDER BY k.conname COLLATE "C", k.contype, k.oid"###;

/// The index parts of a relation for its structure. CockroachDB has no `pg_index_column_has_property`, so the order
/// and NULL placement of a key part are read from `indoption` (bit 1: descending, bit 2: NULLs first), which it fills
/// as PostgreSQL does; an inverted index has neither. `indisready` is always false in CockroachDB and says nothing,
/// so it is not shown.
pub(crate) const STRUCTURE_INDEXES: &str = r###"SELECT "Index", "Type", "Method", "Position", pg_catalog.left("Key part",4097), "Details", "Predicate"
  FROM (SELECT idx.relname AS "Index",
    CASE WHEN i.indisprimary THEN 'Primary' WHEN i.indisunique THEN 'Unique' ELSE 'Index' END AS "Type",
    am.amname AS "Method", p.position AS "Position",
    pg_catalog.pg_get_indexdef(i.indexrelid, p.position, true) AS "Key part",
    pg_catalog.concat_ws(', ',
      CASE WHEN p.position > i.indnkeyatts THEN 'Included column' END,
      CASE WHEN i.indkey[p.position - 1] = 0 THEN 'Expression' END,
      CASE WHEN p.position <= i.indnkeyatts AND am.amname <> 'inverted'
        THEN CASE WHEN (i.indoption[p.position - 1] & 1) = 1 THEN 'Descending' ELSE 'Ascending' END END,
      CASE WHEN p.position <= i.indnkeyatts AND am.amname <> 'inverted'
        THEN CASE WHEN (i.indoption[p.position - 1] & 2) = 2 THEN 'NULLs first' ELSE 'NULLs last' END END,
      CASE WHEN i.indpred IS NOT NULL THEN 'Partial' END,
      CASE WHEN NOT i.indisvalid THEN 'Invalid' END) AS "Details",
    pg_catalog.left(pg_catalog.pg_get_expr(i.indpred, i.indrelid, true), 4097) AS "Predicate",
    i.indisprimary AS primary_index
  FROM pg_catalog.pg_index AS i
  JOIN pg_catalog.pg_class AS c ON c.oid = i.indrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
  JOIN pg_catalog.pg_class AS idx ON idx.oid = i.indexrelid
  JOIN pg_catalog.pg_am AS am ON am.oid = idx.relam
  CROSS JOIN LATERAL pg_catalog.generate_series(1, i.indnatts::INT8) AS p(position)
  WHERE n.nspname = $1 AND c.relname = $2) AS parts
  ORDER BY primary_index DESC, "Index" COLLATE "C", "Position" LIMIT 201"###;

#[cfg(test)]
mod tests {
    use super::*;

    fn source(engine: &str) -> Source {
        serde_json::from_value(serde_json::json!({"engine": engine})).unwrap()
    }

    #[test]
    fn releases_are_read_from_the_version_text() {
        assert_eq!(release("CockroachDB CCL v25.4.24 (aarch64-unknown-linux-gnu, built 2026/12/16 04:52:02, go1.23.12)"), Some((25, 4, 24)));
        assert_eq!(release("CockroachDB OSS v25.1.0-beta.1 (x86_64-pc-linux-gnu, built 2025/01/01)"), Some((25, 1, 0)));
        assert_eq!(release("CockroachDB CCL v25.2.3+dev (x86_64)"), Some((25, 2, 3)));
        for text in
            ["", "PostgreSQL 16.4", "CockroachDB", "CockroachDB CCL 25.4.1", "CockroachDB CCL v25.4", "CockroachDB CCL v25.4.x", "CockroachDB CCL v25.4.1.2"]
        {
            assert_eq!(release(text), None, "{text}");
        }
    }

    #[test]
    fn only_verified_releases_of_the_named_engine_pass() {
        let cockroach = source("cockroach");
        assert_eq!(check_server(&cockroach, Some("CockroachDB CCL v25.4.24 (aarch64)")), Ok(()));
        assert_eq!(check_server(&cockroach, Some("CockroachDB CCL v25.1.0 (x86_64)")), Ok(()));
        assert_eq!(check_server(&cockroach, Some("CockroachDB CCL v24.3.9 (x86_64)")), Err(Issue::UnsupportedServerVersion));
        assert_eq!(check_server(&cockroach, Some("CockroachDB CCL v26.1.0 (x86_64)")), Err(Issue::UnsupportedServerVersion));
        assert_eq!(check_server(&cockroach, Some("something else")), Err(Issue::UnsupportedServerVersion));
        // A PostgreSQL server sends no `crdb_version`.
        assert_eq!(check_server(&cockroach, None), Err(Issue::EngineMismatch));
        let postgres = source("postgres");
        assert_eq!(check_server(&postgres, None), Ok(()));
        assert_eq!(check_server(&postgres, Some("CockroachDB CCL v25.4.24 (aarch64)")), Err(Issue::EngineMismatch));
    }
}
