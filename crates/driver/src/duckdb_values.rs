//! DuckDB values as the grid and the exports show them, exactly.
//!
//! DuckDB's Rust API hands results over as Arrow arrays, which round or refuse some of DuckDB's types (a HUGEINT
//! inside a MAP arrives as a 38-digit decimal, a DECIMAL(38) does not fit the Rust decimal type). So the driver never
//! reads a typed value: every column of a select it builds is DuckDB's own text of the value (`CAST(x AS VARCHAR)`),
//! which is exact for every type (HUGEINT, UHUGEINT, DECIMAL with its scale, the shortest round-trip DOUBLE, BIGNUM,
//! nanosecond timestamps, INTERVAL, UUID, BIT, ENUM, and LIST, ARRAY, STRUCT, MAP and UNION in DuckDB's literal
//! syntax), and BLOB stays bytes. The same expression is what filters and the grid search match, so they match
//! exactly the text the user sees.
//!
//! Timestamps are written as the other engines write them, in ISO 8601 with `T`: TIMESTAMP (and its `_S`, `_MS`, `_NS`
//! variants, with their own precision) with `Z`, as PostgreSQL's `timestamp` and ClickHouse's `DateTime` are shown;
//! TIMESTAMP WITH TIME ZONE as the same instant in UTC with `Z`, as ClickHouse's are (the bundled DuckDB has no ICU,
//! so it has no other zone to show). Values outside years 1 to 9999 and infinities keep DuckDB's text (`(BC)`,
//! `infinity`). Every other type keeps DuckDB's text, as PostgreSQL's arrays keep PostgreSQL's.

use duckdb::core::LogicalTypeId;

/// How a column's values are read and exported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Integers, decimals and BIGNUM: exact digits, a JSON number.
    Exact,
    /// FLOAT and DOUBLE: a JSON number when finite; NaN and infinities have no JSON or CSV form here and fail an
    /// export, as for ClickHouse.
    Float,
    Bool,
    /// Bytes: a hex preview in the grid, `$binary` in JSON Lines, no CSV form.
    Blob,
    Timestamp,
    TimestampTz,
    /// LIST, ARRAY, STRUCT, MAP and UNION: shown in DuckDB's syntax, never sorted.
    Nested,
    /// Every other type, and a type DuckDB could not tell before the parameters were bound.
    Text,
}

pub(crate) fn class(id: Result<LogicalTypeId, u32>) -> Class {
    use LogicalTypeId::*;
    match id {
        Ok(Tinyint | Smallint | Integer | Bigint | UTinyint | USmallint | UInteger | UBigint | Hugeint | UHugeint | Decimal | Bignum) => Class::Exact,
        Ok(Float | Double) => Class::Float,
        Ok(Boolean) => Class::Bool,
        Ok(Blob) => Class::Blob,
        Ok(Timestamp | TimestampS | TimestampMs | TimestampNs) => Class::Timestamp,
        Ok(TimestampTZ) => Class::TimestampTz,
        Ok(List | Array | Struct | Map | Union) => Class::Nested,
        _ => Class::Text,
    }
}

/// Whether a column of this class can order rows. Nested values have no order a user would expect.
pub(crate) fn orderable(class: Class) -> bool {
    class != Class::Nested
}

/// The text of a timestamp in ISO 8601 when it is a finite instant within years 1 to 9999, else DuckDB's text.
fn iso(value: &str, finite: &str) -> String {
    format!(
        "CASE WHEN isfinite({finite}) AND year({finite}) BETWEEN 1 AND 9999 THEN replace(CAST({value} AS VARCHAR), ' ', 'T') || 'Z' ELSE CAST({value} AS VARCHAR) END"
    )
}

/// The text the grid shows for `column` (an already quoted reference), which filters and the search also match. NULL
/// stays NULL and matches nothing. BLOB is matched as the lowercase hex of its bytes, which the grid's preview shows.
pub(crate) fn shown_text(column: &str, class: Class) -> String {
    match class {
        Class::Blob => format!("lower(hex({column}))"),
        Class::Timestamp => iso(column, column),
        Class::TimestampTz => {
            let utc = format!("CAST({column} AS TIMESTAMP)");
            iso(&utc, &utc)
        }
        _ => format!("CAST({column} AS VARCHAR)"),
    }
}

/// What a select reads for `column`: the shown text, or the bytes of a BLOB.
pub(crate) fn read(column: &str, class: Class) -> String {
    if class == Class::Blob { column.to_owned() } else { shown_text(column, class) }
}

/// A grid cell for a value read by [`read`]: DuckDB's text cut as the other engines cut it, or a hex preview of
/// bytes. Anything else is not something the driver selected.
pub(crate) fn cell(value: duckdb::types::ValueRef<'_>) -> Result<crate::values::Value, ()> {
    use duckdb::types::ValueRef;
    match value {
        ValueRef::Null => Ok(crate::values::Value { kind: "null", text: String::new() }),
        ValueRef::Text(text) => Ok(crate::values::bounded_text(text)),
        ValueRef::Blob(bytes) => Ok(crate::values::binary_preview(bytes)),
        _ => Err(()),
    }
}

/// A value as an export writes it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Exported<'a> {
    Null,
    Bool(bool),
    /// Exact digits of an integer, a decimal or a finite float.
    Number(&'a str),
    /// UTF-8 text, protected from spreadsheet formulas in CSV.
    Text(&'a str),
    Binary(&'a [u8]),
}

/// The export value of a value read by [`read`]. A non-finite float, which neither JSON nor the CSV dialect can carry
/// as a number, fails the export.
pub(crate) fn exported(value: duckdb::types::ValueRef<'_>, class: Class) -> Result<Exported<'_>, ()> {
    use duckdb::types::ValueRef;
    Ok(match (value, class) {
        (ValueRef::Null, _) => Exported::Null,
        (ValueRef::Blob(bytes), _) => Exported::Binary(bytes),
        (ValueRef::Text(bytes), class) => {
            let text = std::str::from_utf8(bytes).map_err(|_| ())?;
            match class {
                Class::Exact | Class::Float if crate::data::json_number(text) => Exported::Number(text),
                Class::Exact | Class::Float => return Err(()),
                Class::Bool => match text {
                    "true" => Exported::Bool(true),
                    "false" => Exported::Bool(false),
                    _ => return Err(()),
                },
                _ => Exported::Text(text),
            }
        }
        _ => return Err(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::types::ValueRef;

    #[test]
    fn types_have_their_classes() {
        use LogicalTypeId::*;
        for id in [Tinyint, UBigint, Hugeint, UHugeint, Decimal, Bignum] {
            assert_eq!(class(Ok(id)), Class::Exact, "{id:?}");
        }
        for id in [List, Array, Struct, Map, Union] {
            assert_eq!(class(Ok(id)), Class::Nested, "{id:?}");
            assert!(!orderable(class(Ok(id))));
        }
        for id in [Timestamp, TimestampS, TimestampMs, TimestampNs] {
            assert_eq!(class(Ok(id)), Class::Timestamp, "{id:?}");
        }
        assert_eq!(class(Ok(TimestampTZ)), Class::TimestampTz);
        assert_eq!(class(Ok(Blob)), Class::Blob);
        for id in [Varchar, Uuid, Interval, Bit, Enum, Date, Time, TimeTZ, Invalid] {
            assert_eq!(class(Ok(id)), Class::Text, "{id:?}");
        }
        // A type id this build does not know is shown as DuckDB's text.
        assert_eq!(class(Err(250)), Class::Text);
    }

    #[test]
    fn filters_match_the_shown_text() {
        assert_eq!(shown_text("\"c1\"", Class::Exact), "CAST(\"c1\" AS VARCHAR)");
        assert_eq!(shown_text("\"c1\"", Class::Blob), "lower(hex(\"c1\"))");
        assert_eq!(read("\"c1\"", Class::Blob), "\"c1\"");
        assert_eq!(
            shown_text("\"c1\"", Class::Timestamp),
            "CASE WHEN isfinite(\"c1\") AND year(\"c1\") BETWEEN 1 AND 9999 THEN replace(CAST(\"c1\" AS VARCHAR), ' ', 'T') || 'Z' ELSE CAST(\"c1\" AS VARCHAR) END"
        );
        assert!(shown_text("\"c1\"", Class::TimestampTz).contains("CAST(CAST(\"c1\" AS TIMESTAMP) AS VARCHAR)"));
    }

    #[test]
    fn cells_and_exports_keep_values_exact() {
        assert_eq!(cell(ValueRef::Null).unwrap().kind, "null");
        let big = "170141183460469231731687303715884105727";
        assert_eq!(cell(ValueRef::Text(big.as_bytes())).unwrap(), crate::values::Value { kind: "text", text: big.into() });
        assert_eq!(cell(ValueRef::Blob(&[0xff, 0])).unwrap(), crate::values::Value { kind: "blob", text: "ff00".into() });
        assert!(cell(ValueRef::Int(1)).is_err());
        assert_eq!(exported(ValueRef::Text(big.as_bytes()), Class::Exact), Ok(Exported::Number(big)));
        assert_eq!(
            exported(ValueRef::Text(b"-1234567890123456789012345678.0123456789"), Class::Exact),
            Ok(Exported::Number("-1234567890123456789012345678.0123456789"))
        );
        assert_eq!(exported(ValueRef::Text(b"1.7014118346046923e+38"), Class::Float), Ok(Exported::Number("1.7014118346046923e+38")));
        for text in ["nan", "inf", "-inf"] {
            assert_eq!(exported(ValueRef::Text(text.as_bytes()), Class::Float), Err(()), "{text}");
        }
        assert_eq!(exported(ValueRef::Text(b"true"), Class::Bool), Ok(Exported::Bool(true)));
        assert_eq!(exported(ValueRef::Text(b"[1, NULL]"), Class::Nested), Ok(Exported::Text("[1, NULL]")));
        assert_eq!(exported(ValueRef::Blob(b"\xff"), Class::Blob), Ok(Exported::Binary(b"\xff")));
        assert_eq!(exported(ValueRef::Null, Class::Exact), Ok(Exported::Null));
        assert_eq!(exported(ValueRef::Text(b"\xff"), Class::Text), Err(()));
    }
}
