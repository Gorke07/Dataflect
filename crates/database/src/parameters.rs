use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, Statement, params_from_iter};

use super::{
    Error, InspectablePreview, MAX_ROWS, QueryCancellation, collect_preview, explain_on_connection, inspectable_preview_on_connection, prepare_read_only,
    preview_cancellable,
};

const MAX_NAMES: usize = 24;
const MAX_NAME_BYTES: usize = 64;
pub(super) const MAX_OCCURRENCES: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;
const MAX_TOTAL_BYTES: usize = 48 * 1024;

const INVALID_NAME: Error = Error::InvalidParameter("Use {{name}} with an ASCII letter or underscore first and up to 64 letters, digits or underscores.");
const ADJACENT_NAME: Error = Error::InvalidParameter("Separate SQL parameters from adjacent words or numbers.");
const INVALID_VALUE: Error = Error::InvalidParameter("SQL parameter values must fit in 4 KiB each and 48 KiB in total, without NUL bytes.");
const MISSING_VALUES: Error = Error::InvalidParameter("Provide exactly the SQL parameters required by this statement.");
const MIXED_MARKERS: Error = Error::InvalidParameter("Use only {{name}} placeholders to bind SQL parameters.");

/// A value bound to a `{{name}}` placeholder in a read-only query.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlParameter {
    Text(String),
    Integer(i64),
    Real(f64),
    /// SQLite represents booleans as integer 0 or 1.
    Boolean(bool),
    Null,
}

impl SqlParameter {
    pub(super) fn as_sql(&self) -> ToSqlOutput<'_> {
        ToSqlOutput::Borrowed(match self {
            Self::Text(value) => ValueRef::Text(value.as_bytes()),
            Self::Integer(value) => ValueRef::Integer(*value),
            Self::Real(value) => ValueRef::Real(*value),
            Self::Boolean(value) => ValueRef::Integer(i64::from(*value)),
            Self::Null => ValueRef::Null,
        })
    }
}

/// A read-only SQLite operation that may require parameter values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlReadMode {
    Run,
    Explain,
}

/// A completed preview, or the exact names required before executing it.
#[derive(Debug)]
pub enum SqlReadOutcome {
    Preview(InspectablePreview),
    Parameters(Vec<String>),
}

/// Discover and bind scalar parameters for one read-only SQLite
/// statement, retaining exact preview cells. No statement is stepped when
/// returning required parameter names. Call from a background task.
///
/// # Errors
/// Returns a read-only preview error if the SQL is invalid or unsafe, the
/// values do not exactly match the markers, or the caller cancels.
pub fn sqlite_read_with_parameters(
    path: &Path,
    sql: &str,
    mode: SqlReadMode,
    values: Option<&BTreeMap<String, SqlParameter>>,
    cancellation: &QueryCancellation,
) -> Result<SqlReadOutcome, Error> {
    preview_cancellable(path, sql, cancellation, |connection, sql| {
        let (rewritten, occurrences) = rewrite_parameters(sql)?;
        if occurrences.is_empty() {
            if values.is_some_and(|values| !values.is_empty()) {
                return Err(MISSING_VALUES);
            }
            let preview = match mode {
                SqlReadMode::Run => inspectable_preview_on_connection(connection, sql)?,
                SqlReadMode::Explain => InspectablePreview::from(explain_on_connection(connection, sql)?),
            };
            return Ok(SqlReadOutcome::Preview(preview));
        }

        let mut statement = prepare_read_only(connection, &rewritten)?;
        check_parameter_slots(&statement, occurrences.len())?;
        if mode == SqlReadMode::Explain && statement.is_explain() != 0 {
            return Err(Error::InvalidQuery);
        }
        let names = required_names(&occurrences)?;
        let Some(values) = values else {
            return Ok(SqlReadOutcome::Parameters(names.into_iter().map(str::to_owned).collect()));
        };
        check_values(&names, values)?;

        if mode == SqlReadMode::Explain {
            drop(statement);
            return bound_explain(connection, &rewritten, &occurrences, values).map(SqlReadOutcome::Preview);
        }
        bound_preview(&mut statement, &occurrences, values).map(SqlReadOutcome::Preview)
    })
}

pub(super) fn prepare_bound_query<'connection, 'values>(
    connection: &'connection Connection,
    sql: &str,
    values: &'values BTreeMap<String, SqlParameter>,
) -> Result<(Statement<'connection>, Vec<ToSqlOutput<'values>>), Error> {
    let (sql, occurrences) = rewrite_parameters(sql)?;
    let statement = prepare_read_only(connection, &sql)?;
    check_parameter_slots(&statement, occurrences.len())?;
    check_values(&required_names(&occurrences)?, values)?;
    let arguments = occurrences.into_iter().map(|name| values[name].as_sql()).collect();
    Ok((statement, arguments))
}

pub(super) fn check_parameter_slots(statement: &Statement<'_>, count: usize) -> Result<(), Error> {
    if statement.parameter_count() == count && (1..=count).all(|slot| statement.parameter_name(slot).is_none()) { Ok(()) } else { Err(MIXED_MARKERS) }
}

fn bound_preview(statement: &mut Statement<'_>, occurrences: &[&str], values: &BTreeMap<String, SqlParameter>) -> Result<InspectablePreview, Error> {
    let args = occurrences.iter().map(|name| values[*name].as_sql());
    InspectablePreview::capture(|exact| collect_preview(statement, params_from_iter(args), MAX_ROWS, Some(exact)))
}

fn bound_explain(connection: &Connection, sql: &str, occurrences: &[&str], values: &BTreeMap<String, SqlParameter>) -> Result<InspectablePreview, Error> {
    let mut statement = prepare_read_only(connection, &format!("EXPLAIN QUERY PLAN {sql}"))?;
    check_parameter_slots(&statement, occurrences.len())?;
    let args = occurrences.iter().map(|name| values[*name].as_sql());
    collect_preview(&mut statement, params_from_iter(args), MAX_ROWS, None).map(InspectablePreview::from)
}

pub(super) fn required_names<'a>(occurrences: &[&'a str]) -> Result<Vec<&'a str>, Error> {
    let mut seen = HashSet::new();
    let names: Vec<_> = occurrences.iter().copied().filter(|name| seen.insert(*name)).collect();
    if names.len() > MAX_NAMES {
        return Err(Error::InvalidParameter("Use at most 24 distinct SQL parameter names."));
    }
    Ok(names)
}

pub(super) fn check_values(names: &[&str], values: &BTreeMap<String, SqlParameter>) -> Result<(), Error> {
    if values.len() != names.len() || names.iter().any(|&name| !values.contains_key(name)) {
        return Err(MISSING_VALUES);
    }
    let mut total = 0;
    for value in values.values() {
        match value {
            SqlParameter::Text(text) => {
                if text.len() > MAX_VALUE_BYTES || text.contains('\0') {
                    return Err(INVALID_VALUE);
                }
                total += text.len();
                if total > MAX_TOTAL_BYTES {
                    return Err(INVALID_VALUE);
                }
            }
            SqlParameter::Real(value) if !value.is_finite() => {
                return Err(Error::InvalidParameter("SQL real parameters must be finite."));
            }
            _ => {}
        }
    }
    Ok(())
}

// SQL formatting's lexer is internal and also interprets script structure.
// Only lex the SQLite tokens that can hide these markers. The SQLite parser
// checks the rewritten statement and its anonymous bind slots separately.
pub(super) fn rewrite_parameters(sql: &str) -> Result<(Cow<'_, str>, Vec<&str>), Error> {
    rewrite_parameter_markers(sql, |output, _| output.push('?'))
}

/// Preserve UTF-8 byte positions reported by SQLite for the editor.
pub(super) fn rewrite_parameters_for_check(sql: &str) -> Result<(Cow<'_, str>, Vec<&str>), Error> {
    rewrite_parameter_markers(sql, |output, size| {
        output.push('?');
        output.extend(std::iter::repeat_n(' ', size - 1));
    })
}

fn rewrite_parameter_markers(sql: &str, write_marker: impl Fn(&mut String, usize)) -> Result<(Cow<'_, str>, Vec<&str>), Error> {
    if !sql.contains("{{") {
        return Ok((Cow::Borrowed(sql), Vec::new()));
    }
    let bytes = sql.as_bytes();
    let mut position = 0;
    let mut previous = 0;
    let mut output = String::new();
    let mut names = Vec::new();
    let mut native = false;
    while position < bytes.len() {
        let tail = &bytes[position..];
        position += match tail {
            [b'-', b'-', ..] => tail.iter().position(|&byte| byte == b'\n').unwrap_or(tail.len()),
            [b'/', b'*', body @ ..] => body.windows(2).position(|pair| pair == b"*/").map_or(tail.len(), |end| end + 4),
            [quote @ (b'\'' | b'"' | b'`'), ..] => quoted_end(tail, *quote, true),
            [b'[', ..] => quoted_end(tail, b']', false),
            [b'{', b'{', ..] => {
                let (name, size) = parameter(tail, position.checked_sub(1).map(|previous| bytes[previous]))?;
                if names.len() == MAX_OCCURRENCES {
                    return Err(Error::InvalidParameter("Use SQL parameters at most 128 times per statement."));
                }
                if names.is_empty() {
                    output.reserve(sql.len());
                }
                output.push_str(&sql[previous..position]);
                write_marker(&mut output, size);
                names.push(name);
                previous = position + size;
                size
            }
            [b'?', ..] => {
                native = true;
                1
            }
            [b'$' | b'@' | b':' | b'#', ..] => {
                let size = native_named_end(tail);
                native |= size > 1;
                size
            }
            [first, ..] if identifier_byte(*first) => tail.iter().take_while(|&&byte| identifier_byte(byte)).count(),
            _ => 1,
        };
    }
    if names.is_empty() {
        return Ok((Cow::Borrowed(sql), names));
    }
    if native {
        return Err(MIXED_MARKERS);
    }
    output.push_str(&sql[previous..]);
    Ok((Cow::Owned(output), names))
}

fn quoted_end(tail: &[u8], quote: u8, doubled: bool) -> usize {
    let mut position = 1;
    while let Some(&byte) = tail.get(position) {
        position += 1;
        if byte == quote {
            if doubled && tail.get(position) == Some(&quote) {
                position += 1;
            } else {
                return position;
            }
        }
    }
    tail.len()
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}

fn native_named_end(tail: &[u8]) -> usize {
    let mut position = 1;
    let mut has_name = false;
    while let Some(&byte) = tail.get(position) {
        if identifier_byte(byte) {
            has_name = true;
            position += 1;
        } else if tail[position..].starts_with(b"::") {
            position += 2;
        } else {
            break;
        }
    }
    if !has_name {
        return 1;
    }
    if tail.get(position) == Some(&b'(') {
        let suffix = &tail[position + 1..];
        if let Some(end) = suffix.iter().position(|byte| *byte == b')' || byte.is_ascii_whitespace())
            && suffix[end] == b')'
        {
            position += end + 2;
        }
    }
    position
}

fn parameter(tail: &[u8], before: Option<u8>) -> Result<(&str, usize), Error> {
    let letter = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_';
    let length = tail[2..].iter().take_while(|&&byte| letter(byte) || byte.is_ascii_digit()).count();
    if !(1..=MAX_NAME_BYTES).contains(&length) || !letter(tail[2]) || !tail[2 + length..].starts_with(b"}}") {
        return Err(INVALID_NAME);
    }
    let size = length + 4;
    if before.is_some_and(identifier_byte) || tail.get(size).copied().is_some_and(identifier_byte) {
        return Err(ADJACENT_NAME);
    }
    let name = std::str::from_utf8(&tail[2..2 + length]).map_err(|_| INVALID_NAME)?;
    Ok((name, size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, ExactCell};

    #[test]
    fn discovers_then_binds_values_without_rewriting_quotes_or_draft() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Connection::open(file.path()).unwrap();
        writer.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY); INSERT INTO items VALUES(1);").unwrap();
        let cancellation = QueryCancellation::default();
        let sql = "SELECT '🌊; {{literal}}', {{z}} AS [{{bracket}}], {{a}} AS `{{quoted}}`, {{z}}, {{empty}}, id \
                   FROM items WHERE id=1; -- {{ignored}}";
        let SqlReadOutcome::Parameters(names) = sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, None, &cancellation).unwrap() else {
            panic!("expected discovery without a preview");
        };
        assert_eq!(names, ["z", "a", "empty"]);
        let injected = format!("'); UPDATE items SET id=9; -- {}", "🌱".repeat(100));
        let values = BTreeMap::from([
            ("z".to_owned(), SqlParameter::Text(injected.clone())),
            ("a".to_owned(), SqlParameter::Null),
            ("empty".to_owned(), SqlParameter::Text(String::new())),
        ]);
        let SqlReadOutcome::Preview(result) = sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, Some(&values), &cancellation).unwrap() else {
            panic!("expected a preview for submitted values");
        };
        assert_eq!(result.preview.columns[1..3], ["{{bracket}}", "{{quoted}}"]);
        assert_eq!(result.exact_cell(0, 0), Some(ExactCell::Text("🌊; {{literal}}")));
        assert_eq!(result.exact_cell(0, 1), Some(ExactCell::Text(&injected)));
        assert_eq!(result.preview.rows[0][2], Cell::Null);
        assert_eq!(result.exact_cell(0, 3), Some(ExactCell::Text(&injected)));
        assert_eq!(result.exact_cell(0, 4), Some(ExactCell::Text("")));
        assert_eq!(writer.query_row("SELECT id FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn binds_all_sqlite_storage_classes_and_refuses_nonfinite_reals() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cancellation = QueryCancellation::default();
        let mut values = BTreeMap::from([
            ("text".to_owned(), SqlParameter::Text("7".to_owned())),
            ("integer".to_owned(), SqlParameter::Integer(i64::MIN)),
            ("real".to_owned(), SqlParameter::Real(0.125)),
            ("yes".to_owned(), SqlParameter::Boolean(true)),
            ("no".to_owned(), SqlParameter::Boolean(false)),
            ("null".to_owned(), SqlParameter::Null),
        ]);
        let sql = "SELECT {{text}}, {{integer}}, {{real}}, {{yes}}, {{no}}, {{null}}";
        let SqlReadOutcome::Preview(result) = sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, Some(&values), &cancellation).unwrap() else {
            panic!("expected a bound preview");
        };
        assert_eq!(
            result.preview.rows,
            [vec![
                Cell::Text { value: "7".to_owned(), complete: true },
                Cell::Integer(i64::MIN),
                Cell::Real(0.125),
                Cell::Integer(1),
                Cell::Integer(0),
                Cell::Null
            ]]
        );
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            values.insert("real".to_owned(), SqlParameter::Real(invalid));
            for mode in [SqlReadMode::Run, SqlReadMode::Explain] {
                assert!(matches!(sqlite_read_with_parameters(file.path(), sql, mode, Some(&values), &cancellation), Err(Error::InvalidParameter(_))));
            }
        }
    }

    #[test]
    fn explains_bound_statements_without_stepping_and_preserves_cancellation() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE items(id INTEGER); INSERT INTO items VALUES(1);").unwrap();
        let token = QueryCancellation::default();
        let sql = "SELECT abs(-9223372036854775808) FROM items WHERE id={{filter}}";
        assert!(matches!(
            sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Explain, None, &token),
            Ok(SqlReadOutcome::Parameters(names)) if names == ["filter"]
        ));
        let values = BTreeMap::from([("filter".to_owned(), SqlParameter::Integer(1))]);
        assert!(matches!(
            sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Explain, Some(&values), &token),
            Ok(SqlReadOutcome::Preview(result)) if !result.preview.rows.is_empty()
        ));
        assert!(sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, Some(&values), &token).is_err());
        token.cancel();
        assert!(matches!(sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, Some(&values), &token), Err(Error::Cancelled)));
    }

    #[test]
    fn refuses_mixed_missing_invalid_and_mutating_parameters_before_running() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE items(id INTEGER); INSERT INTO items VALUES(1);").unwrap();
        let token = QueryCancellation::default();
        for sql in [
            "UPDATE items SET id={{x}} RETURNING id",
            "SELECT {{x}}; UPDATE items SET id=2",
            "SELECT {{x}}, ?1",
            "SELECT {{x}}, $named::reg({{inside}})",
            "SELECT {{x}}, :native",
            "SELECT {{x}}, @native",
            "SELECT {{x}}, #native",
            "SELECT {{5bad}}",
            "SELECT x{{joined}}",
            "SELECT {{joined}}2",
        ] {
            assert!(sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, None, &token).is_err(), "{sql}");
        }
        let sql = "SELECT {{x}}";
        for values in [
            BTreeMap::new(),
            BTreeMap::from([("unmatched".to_owned(), SqlParameter::Null)]),
            BTreeMap::from([("x".to_owned(), SqlParameter::Null), ("unmatched".to_owned(), SqlParameter::Null)]),
            BTreeMap::from([("x".to_owned(), SqlParameter::Text("nul\0inside".to_owned()))]),
            BTreeMap::from([("x".to_owned(), SqlParameter::Text("x".repeat(MAX_VALUE_BYTES + 1)))]),
        ] {
            assert!(matches!(sqlite_read_with_parameters(file.path(), sql, SqlReadMode::Run, Some(&values), &token), Err(Error::InvalidParameter(_))));
        }
        assert_eq!(connection.query_row("SELECT id FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    }
}
