//! Bounded, immutable CSV and JSON Lines input for native database imports.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::de::{self, DeserializeSeed, MapAccess, Visitor};
use serde_json::value::RawValue;

use super::{ExportFormat, QueryCancellation};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const MAX_FIELDS: usize = 512;

/// One source value before destination-column validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImportSourceValue {
    Null,
    Text(String),
    /// The decimal or integer spelling from the source JSON.
    Number(String),
    Boolean(bool),
    Blob(Vec<u8>),
}

/// Immutable parsed input. Cloning a document shares its fields and rows.
#[derive(Clone)]
pub struct ImportDocument {
    format: ExportFormat,
    records: Arc<Records>,
}

struct Records {
    names: Vec<String>,
    rows: Vec<Vec<ImportSourceValue>>,
}

impl fmt::Debug for ImportDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportDocument")
            .field("format", &self.format)
            .field("fields", &self.records.names.len())
            .field("rows", &self.records.rows.len())
            .finish()
    }
}

impl ImportDocument {
    /// Read a UTF-8 CSV or JSON Lines document with at most 16 MiB, 10,000 data rows
    /// and 512 fields. Call from a background task.
    ///
    /// # Errors
    /// Rejects malformed, empty, or oversized input and cancellation. Error
    /// locations use one-based logical data rows and field positions.
    pub fn parse(text: &str, format: ExportFormat, cancellation: &QueryCancellation) -> Result<Self, ImportParseError> {
        check_cancelled(cancellation)?;
        if text.len() > MAX_BYTES {
            return Err(ImportParseError::new(ImportParseErrorKind::FileLimit, None, None));
        }
        let records = match format {
            ExportFormat::Csv => parse_csv(text, cancellation)?,
            ExportFormat::JsonLines => parse_jsonl(text, cancellation)?,
        };
        check_cancelled(cancellation)?;
        if records.rows.is_empty() {
            return Err(ImportParseError::new(ImportParseErrorKind::EmptyDocument, None, None));
        }
        Ok(Self { format, records: Arc::new(records) })
    }

    pub fn format(&self) -> ExportFormat {
        self.format
    }

    pub fn field_names(&self) -> &[String] {
        &self.records.names
    }

    pub fn rows(&self) -> &[Vec<ImportSourceValue>] {
        &self.records.rows
    }
}

/// A source parser error containing positions without excerpting file contents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImportParseError {
    pub kind: ImportParseErrorKind,
    pub row: Option<usize>,
    pub field: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportParseErrorKind {
    Cancelled,
    FileLimit,
    RowLimit,
    FieldLimit,
    EmptyDocument,
    InvalidHeader,
    DuplicateField,
    InvalidCsv,
    InvalidJson,
    FieldSetMismatch,
    InvalidValue,
}

impl ImportParseError {
    fn new(kind: ImportParseErrorKind, row: Option<usize>, field: Option<usize>) -> Self {
        Self { kind, row, field }
    }
}

impl fmt::Display for ImportParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ImportParseErrorKind::*;
        f.write_str(match self.kind {
            Cancelled => "Import cancelled.",
            FileLimit => "The import file exceeds 16 MiB.",
            RowLimit => "The import file exceeds 10,000 data rows.",
            FieldLimit => "The import file exceeds 512 fields.",
            EmptyDocument => "The import file has no data rows.",
            InvalidHeader => "An import field name is empty or contains NUL.",
            DuplicateField => "Import field names must be unique.",
            InvalidCsv => "The import file contains invalid CSV.",
            InvalidJson => "Each JSON Lines record must be a valid object.",
            FieldSetMismatch => "The record does not match the import fields.",
            InvalidValue => "An import value is unsupported or malformed.",
        })?;
        if let Some(row) = self.row {
            write!(f, " Data row {row}.")?;
        }
        if let Some(field) = self.field {
            write!(f, " Field {field}.")?;
        }
        Ok(())
    }
}

impl std::error::Error for ImportParseError {}

fn check_cancelled(cancellation: &QueryCancellation) -> Result<(), ImportParseError> {
    if cancellation.is_cancelled() { Err(ImportParseError::new(ImportParseErrorKind::Cancelled, None, None)) } else { Ok(()) }
}

fn validate_name<'a>(name: &'a str, seen: &mut HashSet<&'a str>, row: Option<usize>, field: usize) -> Result<(), ImportParseError> {
    if name.is_empty() || name.contains('\0') {
        Err(ImportParseError::new(ImportParseErrorKind::InvalidHeader, row, Some(field)))
    } else if !seen.insert(name) {
        Err(ImportParseError::new(ImportParseErrorKind::DuplicateField, row, Some(field)))
    } else {
        Ok(())
    }
}

fn parse_csv(text: &str, cancellation: &QueryCancellation) -> Result<Records, ImportParseError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut cursor = CsvCursor { text, cancellation };
    let Some(names) = cursor.record(None)? else {
        return Err(ImportParseError::new(ImportParseErrorKind::EmptyDocument, None, None));
    };
    let names = names.into_iter().map(unescape_slash).collect::<Vec<_>>();
    let mut seen = HashSet::new();
    for (index, name) in names.iter().enumerate() {
        validate_name(name, &mut seen, None, index + 1)?;
    }
    let mut rows = Vec::new();
    while !cursor.text.is_empty() {
        let row = rows.len() + 1;
        if row > MAX_ROWS {
            return Err(ImportParseError::new(ImportParseErrorKind::RowLimit, Some(row), None));
        }
        let Some(fields) = cursor.record(Some(row))? else { break };
        if fields.len() != names.len() {
            let field = fields.len().min(names.len()) + 1;
            return Err(ImportParseError::new(ImportParseErrorKind::FieldSetMismatch, Some(row), Some(field)));
        }
        let values = fields
            .into_iter()
            .enumerate()
            .map(|(field, value)| {
                if value.contains('\0') {
                    return Err(ImportParseError::new(ImportParseErrorKind::InvalidValue, Some(row), Some(field + 1)));
                }
                Ok(match value.as_str() {
                    r"\N" => ImportSourceValue::Null,
                    r"\E" => ImportSourceValue::Text(String::new()),
                    _ => ImportSourceValue::Text(unescape_slash(value)),
                })
            })
            .collect::<Result<_, _>>()?;
        rows.push(values);
    }
    Ok(Records { names, rows })
}

fn unescape_slash(mut value: String) -> String {
    if value.starts_with(r"\\") {
        value.remove(0);
    }
    value
}

struct CsvCursor<'a> {
    text: &'a str,
    cancellation: &'a QueryCancellation,
}

impl CsvCursor<'_> {
    fn record(&mut self, row: Option<usize>) -> Result<Option<Vec<String>>, ImportParseError> {
        if self.text.is_empty() {
            return Ok(None);
        }
        let mut fields = Vec::new();
        loop {
            check_cancelled(self.cancellation)?;
            let field = fields.len() + 1;
            if field > MAX_FIELDS {
                return Err(ImportParseError::new(ImportParseErrorKind::FieldLimit, row, Some(field)));
            }
            let malformed = || ImportParseError::new(ImportParseErrorKind::InvalidCsv, row, Some(field));
            fields.push(
                self.field().map_err(|kind| if kind == ImportParseErrorKind::Cancelled { ImportParseError::new(kind, None, None) } else { malformed() })?,
            );
            match self.text.as_bytes().first() {
                Some(b',') => self.text = &self.text[1..],
                Some(b'\n') => {
                    self.text = &self.text[1..];
                    break;
                }
                Some(b'\r') if self.text.as_bytes().get(1) == Some(&b'\n') => {
                    self.text = &self.text[2..];
                    break;
                }
                None => break,
                _ => return Err(malformed()),
            }
        }
        Ok(Some(fields))
    }

    fn field(&mut self) -> Result<String, ImportParseErrorKind> {
        if let Some(quoted) = self.text.strip_prefix('"') {
            self.text = quoted;
            let mut value = String::new();
            loop {
                let index = find_byte(self.text, |byte| byte == b'"', self.cancellation)?.ok_or(ImportParseErrorKind::InvalidCsv)?;
                value.push_str(&self.text[..index]);
                self.text = &self.text[index + 1..];
                if let Some(remainder) = self.text.strip_prefix('"') {
                    value.push('"');
                    self.text = remainder;
                } else {
                    return Ok(value);
                }
            }
        }
        let end = find_byte(self.text, |byte| matches!(byte, b',' | b'\r' | b'\n' | b'"'), self.cancellation)?.unwrap_or(self.text.len());
        let (value, remaining) = self.text.split_at(end);
        self.text = remaining;
        Ok(value.to_owned())
    }
}

fn find_byte(text: &str, predicate: impl Fn(u8) -> bool, cancellation: &QueryCancellation) -> Result<Option<usize>, ImportParseErrorKind> {
    const SCAN_CHUNK: usize = 64 * 1024;
    for (chunk_index, chunk) in text.as_bytes().chunks(SCAN_CHUNK).enumerate() {
        if cancellation.is_cancelled() {
            return Err(ImportParseErrorKind::Cancelled);
        }
        if let Some(offset) = chunk.iter().copied().position(&predicate) {
            return Ok(Some(chunk_index * SCAN_CHUNK + offset));
        }
    }
    Ok(None)
}

fn parse_jsonl(text: &str, cancellation: &QueryCancellation) -> Result<Records, ImportParseError> {
    let mut lines = text.split_terminator('\n');
    let first = lines.next().ok_or_else(|| ImportParseError::new(ImportParseErrorKind::EmptyDocument, None, None))?;
    let first = json_record(first, 1, cancellation)?;
    if first.is_empty() {
        return Err(ImportParseError::new(ImportParseErrorKind::InvalidHeader, Some(1), None));
    }
    let (names, first_row): (Vec<_>, Vec<_>) = first.into_iter().unzip();
    let positions = names.iter().enumerate().map(|(index, name)| (name.as_str(), index)).collect::<HashMap<_, _>>();
    let mut rows = vec![first_row];
    for line in lines {
        check_cancelled(cancellation)?;
        let row = rows.len() + 1;
        if row > MAX_ROWS {
            return Err(ImportParseError::new(ImportParseErrorKind::RowLimit, Some(row), None));
        }
        let mut ordered = vec![None; names.len()];
        for (index, (name, value)) in json_record(line, row, cancellation)?.into_iter().enumerate() {
            let position =
                positions.get(name.as_str()).ok_or_else(|| ImportParseError::new(ImportParseErrorKind::FieldSetMismatch, Some(row), Some(index + 1)))?;
            ordered[*position] = Some(value);
        }
        let values = ordered
            .into_iter()
            .enumerate()
            .map(|(index, value)| value.ok_or_else(|| ImportParseError::new(ImportParseErrorKind::FieldSetMismatch, Some(row), Some(index + 1))))
            .collect::<Result<_, _>>()?;
        rows.push(values);
    }
    Ok(Records { names, rows })
}

fn json_record(line: &str, row: usize, cancellation: &QueryCancellation) -> Result<Vec<(String, ImportSourceValue)>, ImportParseError> {
    check_cancelled(cancellation)?;
    let mut field = None;
    let mut limit_exceeded = false;
    let mut parser = serde_json::Deserializer::from_str(line);
    let entries = RawObject { field: &mut field, limit_exceeded: &mut limit_exceeded, cancellation }.deserialize(&mut parser);
    check_cancelled(cancellation)?;
    let entries = entries.map_err(|_| {
        let kind = if limit_exceeded { ImportParseErrorKind::FieldLimit } else { ImportParseErrorKind::InvalidJson };
        ImportParseError::new(kind, Some(row), field)
    })?;
    parser.end().map_err(|_| ImportParseError::new(ImportParseErrorKind::InvalidJson, Some(row), None))?;
    let mut seen = HashSet::new();
    for (index, (name, _)) in entries.iter().enumerate() {
        validate_name(name, &mut seen, Some(row), index + 1)?;
    }
    entries
        .into_iter()
        .enumerate()
        .map(|(index, (key, raw))| {
            check_cancelled(cancellation)?;
            let cell = json_value(raw.get()).ok_or_else(|| ImportParseError::new(ImportParseErrorKind::InvalidValue, Some(row), Some(index + 1)))?;
            Ok((key, cell))
        })
        .collect()
}

struct RawObject<'a> {
    field: &'a mut Option<usize>,
    limit_exceeded: &'a mut bool,
    cancellation: &'a QueryCancellation,
}

impl<'de> DeserializeSeed<'de> for RawObject<'_> {
    type Value = Vec<(String, &'de RawValue)>;

    fn deserialize<D: serde::Deserializer<'de>>(self, parser: D) -> Result<Self::Value, D::Error> {
        parser.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for RawObject<'_> {
    type Value = Vec<(String, &'de RawValue)>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("one JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut entries = Vec::new();
        loop {
            if self.cancellation.is_cancelled() {
                return Err(de::Error::custom("cancelled"));
            }
            *self.field = Some(entries.len() + 1);
            let Some(name) = map.next_key()? else { break };
            if entries.len() == MAX_FIELDS {
                *self.limit_exceeded = true;
                return Err(de::Error::custom("too many fields"));
            }
            entries.push((name, map.next_value()?));
        }
        Ok(entries)
    }
}

fn json_value(raw: &str) -> Option<ImportSourceValue> {
    match raw.as_bytes().first()? {
        b'n' => Some(ImportSourceValue::Null),
        b't' => Some(ImportSourceValue::Boolean(true)),
        b'f' => Some(ImportSourceValue::Boolean(false)),
        b'"' => serde_json::from_str(raw).ok().map(ImportSourceValue::Text),
        b'-' | b'0'..=b'9' => Some(ImportSourceValue::Number(raw.to_owned())),
        b'{' => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Binary<'a> {
                #[serde(borrow, rename = "$binary")]
                encoded: std::borrow::Cow<'a, str>,
            }
            let tag: Binary<'_> = serde_json::from_str(raw).ok()?;
            STANDARD.decode(tag.encoded.as_bytes()).ok().map(ImportSourceValue::Blob)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ImportParseErrorKind as Kind, ImportSourceValue as Value, *};

    fn parse(text: &str, format: ExportFormat) -> Result<ImportDocument, ImportParseError> {
        ImportDocument::parse(text, format, &QueryCancellation::default())
    }

    #[test]
    fn import_csv_preserves_quoted_records_and_sqlite_markers() {
        let document = parse(
            concat!(
                "\u{feff}\"Display name\",\"with,comma\",\"literal\"\r\n",
                "\"first\r\nsecond \"\"quoted\"\"\",\"\\N\",\"\\\\N\"\r\n",
                "\\E,,\"'=literal\"\n",
                "42,  spaced  ,\n"
            ),
            ExportFormat::Csv,
        )
        .unwrap();
        assert_eq!(document.format(), ExportFormat::Csv);
        assert_eq!(document.field_names(), ["Display name", "with,comma", "literal"]);
        assert_eq!(
            document.rows(),
            &[
                vec![Value::Text("first\r\nsecond \"quoted\"".into()), Value::Null, Value::Text(r"\N".into())],
                vec![Value::Text(String::new()), Value::Text(String::new()), Value::Text("'=literal".into())],
                vec![Value::Text("42".into()), Value::Text("  spaced  ".into()), Value::Text(String::new())],
            ]
        );
        assert!(std::ptr::eq(document.rows(), document.clone().rows()));
        let blank = parse("col\n\n", ExportFormat::Csv).unwrap();
        assert_eq!(blank.rows(), &[vec![Value::Text(String::new())]]);
    }

    #[test]
    fn import_csv_rejects_ambiguous_or_malformed_fields_by_ordinal() {
        for (input, kind, row, field) in [
            ("a,a\nx,y", Kind::DuplicateField, None, Some(2)),
            ("a,b\n'private'", Kind::FieldSetMismatch, Some(1), Some(2)),
            ("a\nrecord\"secret", Kind::InvalidCsv, Some(1), Some(1)),
            ("a\n\"secret\" after", Kind::InvalidCsv, Some(1), Some(1)),
            ("a\n\"secret", Kind::InvalidCsv, Some(1), Some(1)),
            ("a\n\0secret", Kind::InvalidValue, Some(1), Some(1)),
            ("a,b\n", Kind::EmptyDocument, None, None),
        ] {
            let error = parse(input, ExportFormat::Csv).unwrap_err();
            assert_eq!(error, ImportParseError::new(kind, row, field));
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn import_jsonl_keeps_exact_scalars_and_reorders_to_first_record_fields() {
        let document = parse(
            concat!(
                r#"{"number":-0.00e+900,"b":true,"blob":{"$binary":"AP8="},"text":"hello\u0000🐱","null":null}"#,
                "\r\n",
                r#"{"text":"","b":false,"number":18446744073709551615,"null":"\u005cN","blob":{"$binary":""}}"#,
            ),
            ExportFormat::JsonLines,
        )
        .unwrap();
        assert_eq!(document.field_names(), ["number", "b", "blob", "text", "null"]);
        assert_eq!(
            document.rows(),
            &[
                vec![Value::Number("-0.00e+900".into()), Value::Boolean(true), Value::Blob(vec![0, 255]), Value::Text("hello\0🐱".into()), Value::Null,],
                vec![
                    Value::Number("18446744073709551615".into()),
                    Value::Boolean(false),
                    Value::Blob(vec![]),
                    Value::Text(String::new()),
                    Value::Text(r"\N".into()),
                ],
            ]
        );
    }

    #[test]
    fn import_jsonl_rejects_duplicates_changed_shape_and_malformed_binary() {
        let cases = [
            (r#"{"a":1,"\u0061":2}"#, Kind::DuplicateField, 1, Some(2)),
            ("{\"a\":1}\n{\"b\":2}", Kind::FieldSetMismatch, 2, Some(1)),
            ("{\"a\":1,\"b\":2}\n{\"a\":3}", Kind::FieldSetMismatch, 2, Some(2)),
            (r#"{"a":[]}"#, Kind::InvalidValue, 1, Some(1)),
            (r#"{"a":{"$binary":"AA==","secret":true}}"#, Kind::InvalidValue, 1, Some(1)),
            (r#"{"a":{"$binary":"AA==","$binary":""}}"#, Kind::InvalidValue, 1, Some(1)),
            (r#"{"a":{"$binary":"A!"}}"#, Kind::InvalidValue, 1, Some(1)),
            (r#"{"a":"\uD800"}"#, Kind::InvalidValue, 1, Some(1)),
            (r#"{"a":1} {"a":2}"#, Kind::InvalidJson, 1, None),
        ];
        for (input, kind, row, field) in cases {
            let error = parse(input, ExportFormat::JsonLines).unwrap_err();
            assert_eq!(error, ImportParseError::new(kind, Some(row), field), "{input}");
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn import_caps_bytes_rows_and_fields_and_honors_cancellation() {
        let text = "x".repeat(MAX_BYTES + 1);
        assert_eq!(parse(&text, ExportFormat::Csv).unwrap_err().kind, Kind::FileLimit);
        let text = format!("key\n{}", "value\n".repeat(MAX_ROWS + 1));
        let error = parse(&text, ExportFormat::Csv).unwrap_err();
        assert_eq!((error.kind, error.row), (Kind::RowLimit, Some(MAX_ROWS + 1)));
        let text = "{\"a\":1}\n".repeat(MAX_ROWS + 1);
        let error = parse(&text, ExportFormat::JsonLines).unwrap_err();
        assert_eq!((error.kind, error.row), (Kind::RowLimit, Some(MAX_ROWS + 1)));
        let error = parse(&",".repeat(MAX_FIELDS), ExportFormat::Csv).unwrap_err();
        assert_eq!((error.kind, error.field), (Kind::FieldLimit, Some(MAX_FIELDS + 1)));
        let json = (0..=MAX_FIELDS).map(|index| format!("\"f{index}\":0")).collect::<Vec<_>>().join(",");
        let error = parse(&format!("{{{json}}}"), ExportFormat::JsonLines).unwrap_err();
        assert_eq!((error.kind, error.field), (Kind::FieldLimit, Some(MAX_FIELDS + 1)));
        let cancellation = QueryCancellation::default();
        cancellation.cancel();
        let error = ImportDocument::parse("a\nvalue", ExportFormat::Csv, &cancellation).unwrap_err();
        assert_eq!(error.kind, Kind::Cancelled);
    }
}
