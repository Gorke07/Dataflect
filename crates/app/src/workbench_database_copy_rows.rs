//! Text formats for copying loaded result rows: TSV, CSV, JSON, a Markdown table and SQL INSERT statements.

use std::borrow::Cow;
use std::fmt::Write as _;

use database::{Cell, ExactCell, InspectablePreview, Preview, SqlDialect};

use crate::i18n::{t, tn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Tsv,
    TsvWithHeaders,
    Csv,
    Json,
    Markdown,
    SqlInsert,
}

impl Format {
    pub(super) const ALL: [Self; 6] = [Self::Tsv, Self::TsvWithHeaders, Self::Csv, Self::Json, Self::Markdown, Self::SqlInsert];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Tsv => t("TSV"),
            Self::TsvWithHeaders => t("TSV with headers"),
            Self::Csv => t("CSV"),
            Self::Json => t("JSON"),
            Self::Markdown => t("Markdown table"),
            Self::SqlInsert => t("SQL INSERT statements"),
        }
    }

    /// JSON and SQL are read back as data, so a value that is only partly loaded would silently become a different value.
    fn needs_complete_values(self) -> bool {
        matches!(self, Self::Json | Self::SqlInsert)
    }
}

/// The loaded rows and columns to copy, in grid order.
pub(super) struct Rows<'a> {
    pub(super) preview: &'a Preview,
    /// Exact values retained beside a SQLite preview, used in place of its clipped cells.
    pub(super) exact: Option<&'a InspectablePreview>,
    pub(super) columns: &'a [usize],
    pub(super) rows: &'a [usize],
}

/// What a copy command takes from the grid that has the keyboard: its rows and columns in display order, and where its
/// rows came from, so SQL INSERT statements can name the table.
pub(super) struct Scope<'a> {
    pub(super) preview: &'a Preview,
    pub(super) exact: Option<&'a InspectablePreview>,
    pub(super) columns: Vec<usize>,
    pub(super) rows: Vec<usize>,
    pub(super) dialect: SqlDialect,
    pub(super) relation: Option<(Option<String>, String)>,
    /// Whether `dialect` writes literals the source reads back exactly, so SQL INSERT statements are offered. DuckDB
    /// reads PostgreSQL's text, but not its `'\x..'::bytea` bytes, so its grids do not offer them.
    pub(super) sql_insert: bool,
}

impl Scope<'_> {
    /// The formats this scope offers, in menu order.
    pub(super) fn formats(&self) -> Vec<Format> {
        Format::ALL.into_iter().filter(|format| self.sql_insert || *format != Format::SqlInsert).collect()
    }

    pub(super) fn copy(&self, format: Format) -> Result<Copied, Incomplete> {
        let rows = Rows { preview: self.preview, exact: self.exact, columns: &self.columns, rows: &self.rows };
        let relation = self.relation.as_ref().map(|(schema, name)| (schema.as_deref(), name.as_str()));
        copy(&rows, format, &SqlTarget { dialect: self.dialect, relation })
    }
}

/// The rows to copy: the selected rows in order, or the row at the cursor when none are selected.
pub(super) fn chosen_rows(selected: &std::collections::BTreeSet<usize>, cursor: usize, count: usize) -> Vec<usize> {
    if selected.is_empty() { (cursor < count).then_some(cursor).into_iter().collect() } else { selected.iter().copied().filter(|&row| row < count).collect() }
}

/// Where SQL INSERT statements are written, and how they are quoted.
pub(super) struct SqlTarget<'a> {
    pub(super) dialect: SqlDialect,
    /// Schema (if any) and relation name; query results without one use a placeholder name.
    pub(super) relation: Option<(Option<&'a str>, &'a str)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Copied {
    pub(super) text: String,
    pub(super) rows: usize,
    /// Values that are only partly loaded and end with "…".
    pub(super) clipped: usize,
}

/// Copying refused: this many values are only partly loaded and the format would misrepresent them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Incomplete(pub(super) usize);

enum Value<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(Cow<'a, str>),
    Blob(Cow<'a, [u8]>),
}

struct Field<'a> {
    value: Value<'a>,
    complete: bool,
}

impl Rows<'_> {
    fn field(&self, row: usize, column: usize) -> Field<'_> {
        let exact = self.exact.and_then(|snapshot| snapshot.exact_cell(row, column));
        let (value, complete) = match (self.preview.rows.get(row).and_then(|cells| cells.get(column)), exact) {
            (_, Some(ExactCell::Text(text))) => (Value::Text(Cow::Borrowed(text)), true),
            (_, Some(ExactCell::Blob(bytes))) => (Value::Blob(Cow::Borrowed(bytes)), true),
            (None | Some(Cell::Null), None) => (Value::Null, true),
            (Some(Cell::Integer(value)), None) => (Value::Integer(*value), true),
            (Some(Cell::Real(value)), None) => (Value::Real(*value), true),
            (Some(Cell::Text { value, complete }), None) => (Value::Text(Cow::Borrowed(value)), *complete),
            (Some(Cell::Blob { prefix, length }), None) => (Value::Blob(Cow::Borrowed(prefix)), prefix.len() == *length),
        };
        Field { value, complete }
    }

    fn clipped(&self) -> usize {
        self.rows.iter().map(|&row| self.columns.iter().filter(|&&column| !self.field(row, column).complete).count()).sum()
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.columns.iter().map(|&column| self.preview.columns.get(column).map_or("", String::as_str))
    }
}

/// Says that some copied values are previews, so nobody mistakes them for the full value.
pub(super) fn clipped_note(clipped: usize) -> String {
    tn("{} value is only partly loaded and ends with “…”.", "{} values are only partly loaded and end with “…”.", clipped, &[])
}

/// Says why JSON or SQL was not copied.
pub(super) fn incomplete_note(Incomplete(clipped): Incomplete) -> String {
    tn(
        "Nothing was copied: {} value is only partly loaded, and JSON or SQL would change it. Copy as CSV or TSV instead.",
        "Nothing was copied: {} values are only partly loaded, and JSON or SQL would change them. Copy as CSV or TSV instead.",
        clipped,
        &[],
    )
}

pub(super) fn copy(rows: &Rows<'_>, format: Format, sql: &SqlTarget<'_>) -> Result<Copied, Incomplete> {
    let clipped = rows.clipped();
    if clipped > 0 && format.needs_complete_values() {
        return Err(Incomplete(clipped));
    }
    let text = match format {
        Format::Tsv => delimited(rows, false, '\t'),
        Format::TsvWithHeaders => delimited(rows, true, '\t'),
        Format::Csv => delimited(rows, true, ','),
        Format::Json => json(rows),
        Format::Markdown => markdown(rows),
        Format::SqlInsert => inserts(rows, sql),
    };
    Ok(Copied { text, rows: rows.rows.len(), clipped })
}

fn display(field: &Field<'_>) -> Cow<'static, str> {
    let mut text = match &field.value {
        Value::Null => return Cow::Borrowed(""),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => value.to_string(),
        Value::Text(value) => value.replace('\0', "␀"),
        Value::Blob(bytes) => hex("0x", bytes),
    };
    if !field.complete {
        text.push('…');
    }
    Cow::Owned(text)
}

fn hex(prefix: &str, bytes: &[u8]) -> String {
    let mut output = String::with_capacity(prefix.len() + bytes.len() * 2);
    output.push_str(prefix);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// CSV quotes every present value so an empty string stays distinguishable from NULL, which is an empty field.
/// TSV quotes only when a value holds a tab, a line break or a quote, as spreadsheets do when they copy cells.
fn delimited(rows: &Rows<'_>, headers: bool, separator: char) -> String {
    let csv = separator == ',';
    let line_end = if csv { "\r\n" } else { "\n" };
    let mut output = String::new();
    let push = |output: &mut String, value: Option<&str>, untrusted: bool| {
        let Some(value) = value else { return };
        let escape = untrusted && database::csv_requires_formula_escape(value);
        let quote = csv || value.contains(['\t', '\n', '\r', '"']);
        if quote {
            output.push('"');
        }
        // Spreadsheets can run a formula from a pasted or opened value, even inside quotes.
        if escape {
            output.push('\'');
        }
        if quote {
            output.push_str(&value.replace('"', "\"\""))
        } else {
            output.push_str(value)
        }
        if quote {
            output.push('"');
        }
    };
    if headers {
        for (index, name) in rows.names().enumerate() {
            if index > 0 {
                output.push(separator);
            }
            push(&mut output, Some(&name.replace('\0', "␀")), true);
        }
    }
    for (line, &row) in rows.rows.iter().enumerate() {
        if headers || line > 0 {
            output.push_str(line_end);
        }
        for (index, &column) in rows.columns.iter().enumerate() {
            if index > 0 {
                output.push(separator);
            }
            let field = rows.field(row, column);
            let untrusted = match field.value {
                Value::Text(_) => true,
                Value::Real(value) => !value.is_finite(),
                _ => false,
            };
            let text = (!matches!(field.value, Value::Null)).then(|| display(&field));
            push(&mut output, text.as_deref(), untrusted);
        }
    }
    output
}

fn json(rows: &Rows<'_>) -> String {
    let names: Vec<_> = rows.names().collect();
    let objects: Vec<serde_json::Value> = rows
        .rows
        .iter()
        .map(|&row| {
            let mut object = serde_json::Map::new();
            for (name, &column) in names.iter().zip(rows.columns) {
                let value = match rows.field(row, column).value {
                    Value::Null => serde_json::Value::Null,
                    Value::Integer(value) => value.into(),
                    Value::Real(value) => serde_json::Number::from_f64(value).map_or_else(|| value.to_string().into(), serde_json::Value::Number),
                    Value::Text(value) => value.into_owned().into(),
                    Value::Blob(bytes) => hex("0x", &bytes).into(),
                };
                // A later column with the same name must not hide an earlier one.
                let mut key = (*name).to_owned();
                let mut copy = 2;
                while object.contains_key(&key) {
                    key = format!("{name}_{copy}");
                    copy += 1;
                }
                object.insert(key, value);
            }
            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::to_string_pretty(&objects).unwrap_or_default()
}

fn markdown(rows: &Rows<'_>) -> String {
    let escape = |text: &str| text.replace('\\', "\\\\").replace('|', "\\|").replace("\r\n", "<br>").replace(['\n', '\r'], "<br>");
    let mut output = String::from("|");
    for name in rows.names() {
        let _ = write!(output, " {} |", escape(name));
    }
    output.push_str("\n|");
    for _ in rows.columns {
        output.push_str(" --- |");
    }
    for &row in rows.rows {
        output.push_str("\n|");
        for &column in rows.columns {
            let field = rows.field(row, column);
            let text = if matches!(field.value, Value::Null) { Cow::Borrowed("NULL") } else { display(&field) };
            let _ = write!(output, " {} |", escape(&text));
        }
    }
    output
}

fn inserts(rows: &Rows<'_>, target: &SqlTarget<'_>) -> String {
    use super::related_record::quote_identifier;
    let dialect = target.dialect;
    let relation = match target.relation {
        Some((Some(schema), name)) => format!("{}.{}", quote_identifier(schema, dialect), quote_identifier(name, dialect)),
        Some((None, name)) => quote_identifier(name, dialect),
        None => quote_identifier("table_name", dialect),
    };
    let columns = rows.names().map(|name| quote_identifier(name, dialect)).collect::<Vec<_>>().join(", ");
    let mut output = String::new();
    for (line, &row) in rows.rows.iter().enumerate() {
        if line > 0 {
            output.push('\n');
        }
        let values = rows.columns.iter().map(|&column| sql_literal(&rows.field(row, column).value, dialect)).collect::<Vec<_>>().join(", ");
        let _ = write!(output, "INSERT INTO {relation} ({columns}) VALUES ({values});");
    }
    output
}

fn sql_literal(value: &Value<'_>, dialect: SqlDialect) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) if value.is_finite() => {
            let text = value.to_string();
            // Keep a whole-number REAL a floating-point literal, so it is not read back as an integer.
            if text.contains(['.', 'e', 'E']) { text } else { format!("{text}.0") }
        }
        Value::Real(value) => match dialect {
            SqlDialect::Postgres if value.is_nan() => "'NaN'".into(),
            SqlDialect::Postgres => if *value > 0. { "'Infinity'" } else { "'-Infinity'" }.into(),
            SqlDialect::Sqlite if !value.is_nan() => if *value > 0. { "9e999" } else { "-9e999" }.into(),
            _ => "NULL".into(),
        },
        Value::Text(text) => {
            let mut quoted = text.replace('\'', "''");
            if dialect == SqlDialect::Mysql {
                // MySQL reads backslash escapes inside string literals unless NO_BACKSLASH_ESCAPES is set.
                quoted = quoted.replace('\\', "\\\\");
            }
            let prefix = if dialect == SqlDialect::SqlServer { "N" } else { "" };
            format!("{prefix}'{quoted}'")
        }
        Value::Blob(bytes) => match dialect {
            SqlDialect::Postgres => format!("'{}'::bytea", hex("\\x", bytes)),
            SqlDialect::SqlServer => hex("0x", bytes),
            _ => format!("X'{}'", hex("", bytes)),
        },
    }
}

#[cfg(test)]
#[path = "workbench_database_copy_rows_tests.rs"]
mod tests;
