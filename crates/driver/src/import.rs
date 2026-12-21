//! `native-import-inspect`, `native-import-preview` and `native-import-apply` for PostgreSQL and MySQL
//! (`native_import.go`, `native_import_input.go`, `native_import_target.go`, `native_import_sqlite_copy.go`): a CSV or
//! JSON Lines document, or (PostgreSQL only) a SQLite table copied as JSON Lines, inserted into an existing table after
//! a reviewed preview.

use std::cell::Cell as Flag;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::changes::Column;
use crate::import_values::{self, Bound, Raw};
use crate::issue::Issue;
use crate::postgres::{self, Failure, Grid, Interrupts};
use crate::source::Source;
use crate::values::Value;

pub(crate) const INSPECT: &str = "native-import-inspect";
pub(crate) const APPLY: &str = "native-import-apply";

/// `operationTimeout` for the three operations.
pub(crate) const BUDGET: Duration = Duration::from_secs(90);
/// `nativeImportMaxBytes`.
const MAX_BYTES: usize = 16 << 20;
/// `nativeImportMaxRows`.
const MAX_ROWS: usize = 10_000;
/// `nativeImportSampleLimit`: rows and columns of a preview.
pub(crate) const SAMPLE_LIMIT: usize = 20;
/// `transferMaxFields`.
pub(crate) const MAX_FIELDS: usize = 512;
/// `nativeImportRequestLimit`: the request with the document in base64.
pub const REQUEST_LIMIT: usize = MAX_BYTES.div_ceil(3) * 4 + 512 * 1024;
/// `sqliteCopyFormat`.
const COPY_FORMAT: &str = "sqlite-jsonl";

/// The `native_import` request field (`nativeImportInput`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    #[serde(default)]
    pub(crate) format: String,
    #[serde(default)]
    contents: String,
    #[serde(default)]
    pub(crate) environment: String,
    #[serde(default)]
    source_types: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) mapping: Option<Vec<Mapping>>,
    #[serde(default)]
    pub(crate) digest: String,
}

/// A document field and the column it fills (`nativeImportMapping`).
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mapping {
    #[serde(default)]
    pub(crate) source: String,
    #[serde(default)]
    pub(crate) target: String,
}

/// The answer to an inspection, a preview or an apply (`nativeImportReceipt`).
#[derive(Debug, Serialize)]
pub struct Receipt {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    already_matches: bool,
    rows: usize,
    source_fields: Vec<String>,
    target_fields: Vec<TargetField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<Grid>,
    #[serde(skip_serializing_if = "String::is_empty")]
    digest: String,
}

impl Receipt {
    /// The receipt of an inspection (no preview) or a preview.
    pub(crate) fn reviewed(rows: usize, source_fields: Vec<String>, target_fields: Vec<TargetField>, preview: Option<Grid>, digest: String) -> Self {
        Self { already_matches: false, rows, source_fields, target_fields, preview, digest }
    }

    /// The receipt of an apply: the row count only.
    pub(crate) fn applied(rows: usize) -> Self {
        Self { already_matches: false, rows, source_fields: Vec::new(), target_fields: Vec::new(), preview: None, digest: String::new() }
    }
}

/// A column the document can fill (`nativeImportTargetField`).
#[derive(Debug, Serialize)]
pub(crate) struct TargetField {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) required: bool,
}

/// `nativeImportIssue`: a code, with the 1-based row and field it concerns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ImportIssue {
    code: &'static str,
    #[serde(skip_serializing_if = "is_zero")]
    row: usize,
    #[serde(skip_serializing_if = "is_zero")]
    field: usize,
}

fn is_zero(number: &usize) -> bool {
    *number == 0
}

impl ImportIssue {
    pub(crate) fn new(code: &'static str) -> Self {
        Self { code, row: 0, field: 0 }
    }

    pub(crate) fn at(code: &'static str, row: usize, field: usize) -> Self {
        Self { code, row, field }
    }

    /// Whether the outcome of the commit is unknown.
    pub fn outcome_unknown(&self) -> bool {
        self.code == "commit_unconfirmed"
    }
}

/// Why an import stopped: an issue, or the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Issue(ImportIssue),
    Denied,
}

impl From<ImportIssue> for Stop {
    fn from(issue: ImportIssue) -> Self {
        Self::Issue(issue)
    }
}

pub(crate) fn stop(code: &'static str) -> Stop {
    Stop::Issue(ImportIssue::new(code))
}

impl From<Issue> for Stop {
    /// The budget or SIGTERM ending the work, or a connection that could not be made.
    fn from(issue: Issue) -> Self {
        match issue {
            Issue::Timeout | Issue::Cancelled => stop("cancelled"),
            _ => stop("target_unavailable"),
        }
    }
}

impl Failure for Stop {
    fn interrupted(&self) -> bool {
        *self == stop("cancelled")
    }

    /// Go opens the transaction on a new connection and reads any failure there as an unavailable target.
    fn connect_failed(_: Issue) -> Self {
        stop("target_unavailable")
    }
}

/// `validateNativeImport` for a PostgreSQL request with no other field: the decoded document.
fn validate(operation: &str, source: &Source, object: &Object, input: &Input) -> Result<Vec<u8>, ImportIssue> {
    let apply = operation == APPLY;
    let invalid = ImportIssue::new("invalid_request");
    if object.kind != "table"
        || !crate::data::valid_identifier(&object.schema)
        || !crate::data::valid_identifier(&object.name)
        || source.read_only == apply
        || !matches!(input.format.as_str(), "csv" | "jsonl" | COPY_FORMAT)
        || input.format == COPY_FORMAT && source.engine != "postgres"
        || !matches!(input.environment.as_str(), "development" | "staging")
    {
        return Err(invalid);
    }
    if input.source_types.as_ref().is_some_and(|types| input.format != COPY_FORMAT || types.is_empty() || types.len() > MAX_FIELDS) {
        return Err(ImportIssue::new("invalid_mapping"));
    }
    if operation == INSPECT {
        if input.mapping.is_some() || !input.digest.is_empty() {
            return Err(invalid);
        }
    } else {
        let mapped = input.mapping.as_ref().map_or(0, Vec::len);
        if mapped == 0 || mapped > MAX_FIELDS {
            return Err(ImportIssue::new("invalid_mapping"));
        }
        if apply {
            if !crate::migration::valid_digest(&input.digest) {
                return Err(ImportIssue::new("review_changed"));
            }
        } else if !input.digest.is_empty() {
            return Err(invalid);
        }
    }
    if input.contents.len() > MAX_BYTES.div_ceil(3) * 4 {
        return Err(ImportIssue::new("limit"));
    }
    // Go's decoder skips line breaks anywhere in the text.
    let contents: Vec<u8> = input.contents.bytes().filter(|byte| !matches!(byte, b'\r' | b'\n')).collect();
    let data = base64::engine::general_purpose::STANDARD.decode(contents).map_err(|_| ImportIssue::new("invalid_document"))?;
    if data.is_empty() || std::str::from_utf8(&data).is_err() {
        return Err(ImportIssue::new("invalid_document"));
    }
    if data.len() > MAX_BYTES {
        return Err(ImportIssue::new("limit"));
    }
    Ok(data)
}

/// What a walk over the document reports to: the field names once, then each row.
pub(crate) trait Visit {
    fn fields(&mut self, _names: &[String]) -> Result<(), ImportIssue> {
        Ok(())
    }

    fn row(&mut self, _row: usize, _values: &[Raw]) -> Result<(), ImportIssue> {
        Ok(())
    }
}

/// A walk that only counts.
pub(crate) struct Count;

impl Visit for Count {}

/// `nativeImportInputWalker`.
struct Walker<'a> {
    fields: Vec<String>,
    rows: usize,
    visit: &'a mut dyn Visit,
}

impl Walker<'_> {
    fn accept_fields(&mut self, fields: Vec<String>) -> Result<(), ImportIssue> {
        if fields.is_empty() {
            return Err(ImportIssue::new("invalid_document"));
        }
        if fields.len() > MAX_FIELDS {
            return Err(ImportIssue::new("limit"));
        }
        let mut seen = HashSet::new();
        for (index, name) in fields.iter().enumerate() {
            if !crate::data::valid_identifier(name) || !seen.insert(name.as_str()) {
                return Err(ImportIssue::at("invalid_document", 0, index + 1));
            }
        }
        self.visit.fields(&fields)?;
        self.fields = fields;
        Ok(())
    }

    fn accept_row(&mut self, values: &[Raw]) -> Result<(), ImportIssue> {
        self.rows += 1;
        if self.rows > MAX_ROWS {
            return Err(ImportIssue::at("limit", self.rows, 0));
        }
        self.visit.row(self.rows, values)
    }

    fn csv(&mut self, data: &[u8]) -> Result<(), ImportIssue> {
        let mut reader = CsvReader { data, position: 0 };
        let header = match reader.read_record() {
            Ok(Some(header)) if !header.is_empty() => header,
            _ => return Err(ImportIssue::new("invalid_document")),
        };
        let mut header: Vec<String> = header.into_iter().map(|field| String::from_utf8_lossy(&field).into_owned()).collect();
        if let Some(first) = header[0].strip_prefix('\u{feff}') {
            header[0] = first.to_owned();
        }
        let count = header.len();
        self.accept_fields(header)?;
        loop {
            let record = match reader.read_record() {
                Ok(None) => return Ok(()),
                Ok(Some(record)) if record.len() == count => record,
                _ => return Err(ImportIssue::at("invalid_document", self.rows + 1, 0)),
            };
            let mut values = Vec::with_capacity(count);
            for (index, cell) in record.iter().enumerate() {
                let cell = std::str::from_utf8(cell).ok().and_then(decode_csv_cell);
                values.push(cell.ok_or(ImportIssue::at("invalid_document", self.rows + 1, index + 1))?);
            }
            self.accept_row(&values)?;
        }
    }

    fn jsonl(&mut self, mut data: &[u8]) -> Result<(), ImportIssue> {
        while !data.is_empty() {
            let (line, rest) = match data.iter().position(|byte| *byte == b'\n') {
                Some(end) => (&data[..end], &data[end + 1..]),
                None => (data, &data[data.len()..]),
            };
            data = rest;
            let record = parse_record(line).ok_or(ImportIssue::at("invalid_document", self.rows + 1, 0))?;
            if self.rows == 0 {
                self.accept_fields(record.iter().map(|(name, _)| name.clone()).collect())?;
            }
            if record.len() != self.fields.len() {
                return Err(ImportIssue::at("invalid_document", self.rows + 1, 0));
            }
            let mut by_name: HashMap<&str, &Raw> = record.iter().map(|(name, value)| (name.as_str(), value)).collect();
            let mut values = Vec::with_capacity(self.fields.len());
            for (index, name) in self.fields.iter().enumerate() {
                let value = by_name.remove(name.as_str()).ok_or(ImportIssue::at("invalid_document", self.rows + 1, index + 1))?;
                values.push(value.clone());
            }
            self.accept_row(&values)?;
        }
        Ok(())
    }
}

/// `walkNativeImport`: the field names and the row count, after every row passed `visit`.
pub(crate) fn walk(format: &str, data: &[u8], visit: &mut dyn Visit) -> Result<(Vec<String>, usize), ImportIssue> {
    let mut walker = Walker { fields: Vec::new(), rows: 0, visit };
    if format == "csv" {
        walker.csv(data)?;
    } else {
        walker.jsonl(data)?;
    }
    if walker.rows == 0 {
        return Err(ImportIssue::new("invalid_document"));
    }
    Ok((walker.fields, walker.rows))
}

/// Go's `encoding/csv` reader with its defaults: a comma, no comments, strict quotes and leading spaces kept.
struct CsvReader<'a> {
    data: &'a [u8],
    position: usize,
}

fn length_nl(line: &[u8]) -> usize {
    usize::from(line.last() == Some(&b'\n'))
}

impl CsvReader<'_> {
    /// `readLine`: the next line with its newline, `\r\n` as `\n`, or `None` at the end.
    fn read_line(&mut self) -> Option<Vec<u8>> {
        let rest = &self.data[self.position..];
        if rest.is_empty() {
            return None;
        }
        let (mut line, last) = match rest.iter().position(|byte| *byte == b'\n') {
            Some(end) => (rest[..=end].to_vec(), false),
            None => (rest.to_vec(), true),
        };
        self.position += line.len();
        // For backwards compatibility, Go drops a trailing \r before the end of the input.
        if last && line.last() == Some(&b'\r') {
            line.pop();
        }
        let n = line.len();
        if n >= 2 && line[n - 2] == b'\r' && line[n - 1] == b'\n' {
            line[n - 2] = b'\n';
            line.truncate(n - 1);
        }
        Some(line)
    }

    /// `readRecord`: the next record, `None` at the end, or an error for a quote out of place.
    fn read_record(&mut self) -> Result<Option<Vec<Vec<u8>>>, ()> {
        let mut line = loop {
            match self.read_line() {
                None => return Ok(None),
                Some(line) if line.len() == length_nl(&line) => continue,
                Some(line) => break line,
            }
        };
        let mut fields = Vec::new();
        let mut field = Vec::new();
        loop {
            if line.first() != Some(&b'"') {
                let comma = line.iter().position(|byte| *byte == b',');
                let end = comma.unwrap_or(line.len() - length_nl(&line));
                if line[..end].contains(&b'"') {
                    return Err(());
                }
                fields.push(line[..end].to_vec());
                match comma {
                    Some(comma) => {
                        line.drain(..=comma);
                        continue;
                    }
                    None => return Ok(Some(fields)),
                }
            }
            line.remove(0);
            loop {
                if let Some(quote) = line.iter().position(|byte| *byte == b'"') {
                    field.extend_from_slice(&line[..quote]);
                    line.drain(..=quote);
                    match line.first() {
                        Some(b'"') => {
                            field.push(b'"');
                            line.remove(0);
                        }
                        Some(b',') => {
                            line.remove(0);
                            fields.push(std::mem::take(&mut field));
                            break;
                        }
                        _ if length_nl(&line) == line.len() => {
                            fields.push(std::mem::take(&mut field));
                            return Ok(Some(fields));
                        }
                        _ => return Err(()),
                    }
                } else if !line.is_empty() {
                    field.extend_from_slice(&line);
                    line = self.read_line().unwrap_or_default();
                } else {
                    // The input ended inside the quotes.
                    return Err(());
                }
            }
        }
    }
}

/// `decodeCSVCell`: `\N` is NULL, `\E` empty text, `\Q` a Go-quoted string and `\\` an escaped leading backslash.
fn decode_csv_cell(text: &str) -> Option<Raw> {
    if text.contains('\0') {
        return None;
    }
    match text {
        "\\N" => return Some(Raw::Null),
        "\\E" => return Some(Raw::Text(String::new())),
        _ => {}
    }
    if let Some(quoted) = text.strip_prefix("\\Q") {
        let decoded = String::from_utf8(unquote(quoted.as_bytes())?).ok()?;
        return (!decoded.contains('\0')).then_some(Raw::Text(decoded));
    }
    if text.starts_with("\\\\") {
        return Some(Raw::Text(text[1..].to_owned()));
    }
    Some(Raw::Text(text.to_owned()))
}

/// `strconv.Unquote`: the bytes of a Go string, raw string or character literal.
fn unquote(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() < 2 {
        return None;
    }
    let quote = input[0];
    let end = input[1..].iter().position(|byte| *byte == quote)? + 2;
    match quote {
        b'`' => (end == input.len()).then(|| input[1..end - 1].iter().copied().filter(|byte| *byte != b'\r').collect()),
        b'"' | b'\'' => {
            let inner = &input[1..end - 1];
            if !inner.contains(&b'\\') && !inner.contains(&b'\n') {
                let valid = match quote {
                    b'"' => std::str::from_utf8(inner).is_ok(),
                    _ => match std::str::from_utf8(inner) {
                        Ok(text) => text.chars().next().is_none_or(|first| first.len_utf8() == inner.len()),
                        // An invalid first byte decodes as one RuneError byte.
                        Err(_) => false,
                    },
                };
                if valid {
                    return (end == input.len()).then(|| inner.to_vec());
                }
            }
            let mut out = Vec::new();
            let mut rest = &input[1..];
            while let Some(&first) = rest.first() {
                if first == quote {
                    break;
                }
                if first == b'\n' {
                    return None;
                }
                let (value, multibyte, tail) = unquote_char(rest, quote)?;
                rest = tail;
                if value < 0x80 || !multibyte {
                    out.push(value as u8);
                } else {
                    let mut buffer = [0; 4];
                    out.extend_from_slice(char::from_u32(value)?.encode_utf8(&mut buffer).as_bytes());
                }
                if quote == b'\'' {
                    break;
                }
            }
            if rest.first() != Some(&quote) || rest.len() != 1 {
                return None;
            }
            Some(out)
        }
        _ => None,
    }
}

/// `strconv.UnquoteChar`.
fn unquote_char(input: &[u8], quote: u8) -> Option<(u32, bool, &[u8])> {
    let first = *input.first()?;
    if first == quote && (quote == b'\'' || quote == b'"') {
        return None;
    }
    if first >= 0x80 {
        let length = match first {
            0xF0.. => 4,
            0xE0.. => 3,
            _ => 2,
        };
        let character = std::str::from_utf8(input.get(..length)?).ok()?.chars().next()?;
        return Some((character as u32, true, &input[length..]));
    }
    if first != b'\\' {
        return Some((u32::from(first), false, &input[1..]));
    }
    let escape = *input.get(1)?;
    let rest = &input[2..];
    let simple = |value: u8| Some((u32::from(value), false, rest));
    match escape {
        b'a' => simple(7),
        b'b' => simple(8),
        b'f' => simple(12),
        b'n' => simple(b'\n'),
        b'r' => simple(b'\r'),
        b't' => simple(b'\t'),
        b'v' => simple(11),
        b'x' | b'u' | b'U' => {
            let digits = match escape {
                b'x' => 2,
                b'u' => 4,
                _ => 8,
            };
            let hex = rest.get(..digits)?;
            let mut value: u32 = 0;
            for digit in hex {
                value = value << 4 | char::from(*digit).to_digit(16)?;
            }
            let rest = &rest[digits..];
            if escape == b'x' {
                return Some((value, false, rest));
            }
            char::from_u32(value)?;
            Some((value, true, rest))
        }
        b'0'..=b'7' => {
            let mut value = u32::from(escape - b'0');
            for digit in rest.get(..2)? {
                if !(b'0'..=b'7').contains(digit) {
                    return None;
                }
                value = value << 3 | u32::from(digit - b'0');
            }
            (value <= 255).then_some((value, false, &rest[2..]))
        }
        b'\\' => simple(b'\\'),
        b'\'' | b'"' => (escape == quote).then_some((u32::from(escape), false, rest)),
        _ => None,
    }
}

/// `parseJSONLImportRecord`: one JSON object per line, with unique keys and scalar values; `{"$binary": "…"}` is
/// standard base64 for bytes. Numbers keep their text.
fn parse_record(line: &[u8]) -> Option<Vec<(String, Raw)>> {
    if !import_values::valid_surrogates(line) {
        return None;
    }
    let mut parser = Json { input: line, index: 0 };
    parser.expect(b'{')?;
    let mut record: Vec<(String, Raw)> = Vec::new();
    let mut names = HashSet::new();
    if parser.peek() == Some(b'}') {
        return None;
    }
    loop {
        if record.len() == MAX_FIELDS {
            return None;
        }
        parser.skip_space();
        let name = parser.string()?;
        if !names.insert(name.clone()) {
            return None;
        }
        parser.expect(b':')?;
        let value = parser.cell()?;
        record.push((name, value));
        match parser.next()? {
            b',' => {}
            b'}' => break,
            _ => return None,
        }
    }
    parser.skip_space();
    (parser.index == line.len()).then_some(record)
}

/// A strict JSON reader over one line.
struct Json<'a> {
    input: &'a [u8],
    index: usize,
}

impl Json<'_> {
    fn skip_space(&mut self) {
        while matches!(self.input.get(self.index), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.index += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_space();
        self.input.get(self.index).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.index += 1;
        Some(byte)
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        (self.next()? == byte).then_some(())
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        let end = self.index + word.len();
        (self.input.get(self.index..end)? == word).then(|| self.index = end)
    }

    /// A string at the current position, without leading space.
    fn string(&mut self) -> Option<String> {
        if self.input.get(self.index) != Some(&b'"') {
            return None;
        }
        self.index += 1;
        let mut out = String::new();
        loop {
            let byte = *self.input.get(self.index)?;
            self.index += 1;
            match byte {
                b'"' => return Some(out),
                0..0x20 => return None,
                b'\\' => {
                    let escape = *self.input.get(self.index)?;
                    self.index += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let high = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&high) {
                                self.literal(b"\\u")?;
                                let low = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&low) {
                                    return None;
                                }
                                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                            } else {
                                high
                            };
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // The document is valid UTF-8: copy the whole character.
                    let start = self.index - 1;
                    let length = match byte {
                        0xF0.. => 4,
                        0xE0.. => 3,
                        0xC0.. => 2,
                        _ => 1,
                    };
                    out.push_str(std::str::from_utf8(self.input.get(start..start + length)?).ok()?);
                    self.index = start + length;
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.input.get(self.index..self.index + 4)?;
        self.index += 4;
        digits.iter().try_fold(0, |value, digit| Some(value << 4 | char::from(*digit).to_digit(16)?))
    }

    /// A JSON number, as written.
    fn number(&mut self) -> Option<String> {
        let start = self.index;
        let digits = |parser: &mut Self| {
            let begin = parser.index;
            while parser.input.get(parser.index).is_some_and(u8::is_ascii_digit) {
                parser.index += 1;
            }
            parser.index > begin
        };
        if self.input.get(self.index) == Some(&b'-') {
            self.index += 1;
        }
        match self.input.get(self.index) {
            Some(b'0') => self.index += 1,
            Some(b'1'..=b'9') => {
                digits(self);
            }
            _ => return None,
        }
        if self.input.get(self.index) == Some(&b'.') {
            self.index += 1;
            if !digits(self) {
                return None;
            }
        }
        if matches!(self.input.get(self.index), Some(b'e' | b'E')) {
            self.index += 1;
            if matches!(self.input.get(self.index), Some(b'+' | b'-')) {
                self.index += 1;
            }
            if !digits(self) {
                return None;
            }
        }
        String::from_utf8(self.input[start..self.index].to_vec()).ok()
    }

    /// `decodeJSONLImportCell`.
    fn cell(&mut self) -> Option<Raw> {
        match self.peek()? {
            b'"' => self.string().map(Raw::Text),
            b'{' => {
                self.index += 1;
                self.skip_space();
                if self.string()? != "$binary" {
                    return None;
                }
                self.expect(b':')?;
                self.skip_space();
                let text = self.string()?;
                if text.contains(['\r', '\n']) {
                    return None;
                }
                self.expect(b'}')?;
                base64::engine::general_purpose::STANDARD.decode(text).ok().map(Raw::Bytes)
            }
            b't' => self.literal(b"true").map(|()| Raw::Bool(true)),
            b'f' => self.literal(b"false").map(|()| Raw::Bool(false)),
            b'n' => self.literal(b"null").map(|()| Raw::Null),
            b'-' | b'0'..=b'9' => self.number().map(Raw::Number),
            _ => None,
        }
    }
}

/// `nativeImportTargetFields`: the columns the document can fill.
fn target_fields(columns: &[Column], mysql: bool) -> Result<Vec<TargetField>, ImportIssue> {
    let unavailable = ImportIssue::new("target_unavailable");
    if columns.is_empty() || columns.len() > MAX_FIELDS {
        return Err(unavailable);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for column in columns {
        if !crate::data::valid_identifier(&column.Name)
            || !seen.insert(column.Name.as_str())
            || column.Type.is_empty()
            || column.Type.len() > 4096
            || column.Type.contains('\0')
        {
            return Err(unavailable);
        }
        if !column.Generated && import_values::engine_type_supported(column, mysql) {
            out.push(TargetField { name: column.Name.clone(), data_type: column.Type.clone(), required: import_values::required(column) });
        } else if import_values::required(column) {
            return Err(unavailable);
        }
    }
    if out.is_empty() {
        return Err(unavailable);
    }
    Ok(out)
}

/// What is sent for each mapped column of a row.
type Args = Vec<Bound>;

/// `nativeImportBinding`: for each mapped column (an index into the table's columns), the document field it takes;
/// for MySQL, the session's fixed offset that explicit instants are written in.
struct Binding {
    fields: Vec<usize>,
    source: Vec<usize>,
    mysql: bool,
    zone: Option<i64>,
}

/// `resolveNativeImportMapping`.
fn resolve(mapping: &[Mapping], input: &[String], columns: &[Column], mysql: bool) -> Result<Binding, ImportIssue> {
    let source: HashMap<&str, usize> = input.iter().enumerate().map(|(index, name)| (name.as_str(), index)).collect();
    let target: HashMap<&str, usize> = columns.iter().enumerate().map(|(index, column)| (column.Name.as_str(), index)).collect();
    let mut binding = Binding { fields: Vec::with_capacity(mapping.len()), source: Vec::with_capacity(mapping.len()), mysql, zone: None };
    let (mut used_source, mut used_target) = (HashSet::new(), HashSet::new());
    for pair in mapping {
        let index = source.get(pair.source.as_str()).copied();
        let field = target.get(pair.target.as_str()).copied();
        let usable = field.is_some_and(|field| !columns[field].Generated && import_values::engine_type_supported(&columns[field], mysql));
        if index.is_none() || !usable || used_source.contains(pair.source.as_str()) || used_target.contains(pair.target.as_str()) {
            return Err(ImportIssue::at("invalid_mapping", 0, index.map_or(0, |index| index + 1)));
        }
        used_source.insert(pair.source.as_str());
        used_target.insert(pair.target.as_str());
        binding.fields.push(field.expect("usable"));
        binding.source.push(index.expect("present"));
    }
    if columns.iter().any(|column| import_values::required(column) && !used_target.contains(column.Name.as_str())) {
        return Err(ImportIssue::new("missing_required"));
    }
    Ok(binding)
}

/// Whether CSV text is exactly one JSON number, as a numeric column takes it.
pub(crate) fn json_number(text: &str) -> bool {
    let mut parser = Json { input: text.as_bytes(), index: 0 };
    parser.number().is_some() && parser.index == text.len()
}

/// `nativeImportCSVType`: numbers and Booleans from CSV text, for columns of those types.
fn csv_type(field: &Column, item: Raw, mysql: bool) -> Result<Raw, ()> {
    let Raw::Text(text) = item else { return Ok(item) };
    let base = import_values::engine_base_type(field, mysql);
    if import_values::integer_bits(&base) != 0 || import_values::float_bits(&base) != 0 || base == "NUMERIC" || base == "DECIMAL" {
        return if json_number(&text) { Ok(Raw::Number(text)) } else { Err(()) };
    }
    if base == "BOOLEAN" {
        return match text.to_lowercase().as_str() {
            "true" => Ok(Raw::Bool(true)),
            "false" => Ok(Raw::Bool(false)),
            _ => Err(()),
        };
    }
    Ok(Raw::Text(text))
}

/// `legacyPostgresImportTime`: dates and wall times that earlier exports wrote as UTC timestamps.
fn legacy_time(field: &Column, item: Raw) -> Raw {
    let Raw::Text(text) = &item else { return item };
    if !text.ends_with('Z') {
        return item;
    }
    match import_values::base_type(field).as_str() {
        "DATE" => {
            if let Some(date) = text.strip_suffix("T00:00:00Z") {
                return Raw::Text(date.to_owned());
            }
        }
        "TIMESTAMP" | "TIMESTAMP WITHOUT TIME ZONE" if import_values::go_time::parses(import_values::go_time::RFC3339_NANO, text) && canonical_utc(text) => {
            return Raw::Text(text[..text.len() - 1].to_owned());
        }
        _ => {}
    }
    item
}

/// `mysqlImportTimestamp`: a TIMESTAMP given as an instant with an offset, written as the wall time of the session's
/// fixed zone, since both vendors read the bound wall time in that zone. Without a fixed zone it cannot be written.
fn mysql_timestamp(field: &Column, item: Raw, zone: Option<i64>) -> Result<Raw, ()> {
    let Raw::Text(text) = &item else { return Ok(item) };
    if import_values::engine_base_type(field, true) != "TIMESTAMP" || !offset_timestamp(text) {
        return Ok(item);
    }
    let zone = zone.ok_or(())?;
    if !import_values::go_time::parses(import_values::go_time::RFC3339_NANO, text) || text.starts_with("0000") || text.ends_with("-00:00") {
        return Err(());
    }
    let number = |range: std::ops::Range<usize>| text[range].parse::<i64>().unwrap_or_default();
    let rest = &text[19..];
    let (fraction, offset) = match rest.strip_prefix('.') {
        Some(rest) => {
            let end = rest.find(|char: char| !char.is_ascii_digit()).unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        }
        None => ("", rest),
    };
    let offset = match offset {
        "Z" => 0,
        _ => {
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            sign * (offset[1..3].parse::<i64>().unwrap_or_default() * 3600 + offset[4..6].parse::<i64>().unwrap_or_default() * 60)
        }
    };
    let days = crate::mysql_export::days_from_civil(number(0..4), number(5..7), number(8..10));
    let seconds = days * 86_400 + number(11..13) * 3600 + number(14..16) * 60 + number(17..19) - offset + zone;
    let (year, month, day) = crate::values::civil_from_days(i128::from(seconds.div_euclid(86_400)));
    let time = seconds.rem_euclid(86_400);
    // Layout `2006-01-02 15:04:05.999999999`: the fraction without trailing zeros, and no point when it is zero.
    let mut out = format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", time / 3600, time / 60 % 60, time % 60);
    let fraction = fraction.trim_end_matches('0');
    if !fraction.is_empty() {
        out.push('.');
        out.push_str(fraction);
    }
    Ok(Raw::Text(out))
}

/// `mysqlImportOffsetTimestamp`: `YYYY-MM-DDTHH:MM:SS[.fraction]` with `Z` or an offset up to ±23:59.
fn offset_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    let shape = b"dddd-dd-ddTdd:dd:dd";
    if bytes.len() < shape.len() || !shape.iter().zip(bytes).all(|(want, have)| if *want == b'd' { have.is_ascii_digit() } else { want == have }) {
        return false;
    }
    let mut rest = &bytes[shape.len()..];
    if let Some(fraction) = rest.strip_prefix(b".") {
        let digits = fraction.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if !(1..=9).contains(&digits) {
            return false;
        }
        rest = &fraction[digits..];
    }
    match rest {
        b"Z" => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            (matches!(h1, b'0' | b'1') && h2.is_ascii_digit() || *h1 == b'2' && (b'0'..=b'3').contains(h2)) && (b'0'..=b'5').contains(m1) && m2.is_ascii_digit()
        }
        _ => false,
    }
}

/// Whether a parsed UTC timestamp is spelled as Go's `RFC3339Nano` formats it: two-digit fields, `T`, and a fraction
/// of at most nine digits without trailing zeros.
fn canonical_utc(text: &str) -> bool {
    let bytes = text.as_bytes();
    let shape = b"dddd-dd-ddTdd:dd:dd";
    if bytes.len() < shape.len() + 1 || !shape.iter().zip(bytes).all(|(want, have)| if *want == b'd' { have.is_ascii_digit() } else { want == have }) {
        return false;
    }
    match &bytes[shape.len()..] {
        b"Z" => true,
        [b'.', fraction @ .., b'Z'] => (1..=9).contains(&fraction.len()) && fraction.iter().all(u8::is_ascii_digit) && fraction.last() != Some(&b'0'),
        _ => false,
    }
}

/// `nativeImportSampleCell`.
pub(crate) fn sample_cell(item: &Raw) -> Value {
    match item {
        Raw::Number(text) => {
            let mut cell = crate::values::bounded_text(text.as_bytes());
            if cell.kind == "text" {
                cell.kind = "number";
            }
            cell
        }
        Raw::Bool(value) => Value { kind: "boolean", text: value.to_string() },
        Raw::Bytes(data) => crate::values::binary_preview(data),
        Raw::Null => Value { kind: "null", text: String::new() },
        Raw::Text(text) => crate::values::bounded_text(text.as_bytes()),
    }
}

impl Binding {
    /// `nativeImportBinding.bind`: the text sent for each mapped column, and the preview cells when asked.
    fn bind(&self, columns: &[Column], format: &str, row: usize, values: &[Raw], samples: bool) -> Result<(Args, Option<Vec<Value>>), ImportIssue> {
        let mut args = Vec::with_capacity(self.fields.len());
        let mut sample = samples.then(|| Vec::with_capacity(self.fields.len().min(SAMPLE_LIMIT)));
        for (field, index) in self.fields.iter().zip(&self.source) {
            let field = &columns[*field];
            let invalid = ImportIssue::at("invalid_value", row, index + 1);
            let mut item = values[*index].clone();
            if format == "csv" {
                item = csv_type(field, item, self.mysql).map_err(|()| invalid)?;
            }
            let item = if self.mysql { mysql_timestamp(field, item, self.zone).map_err(|()| invalid)? } else { legacy_time(field, item) };
            import_values::engine_validate(field, &item, self.mysql).map_err(|()| invalid)?;
            args.push(if self.mysql {
                import_values::bind_mysql(field, &item).map_err(|()| invalid)?
            } else {
                import_values::bind(field, &item).map(|text| text.map_or(Bound::Null, Bound::Text)).map_err(|()| invalid)?
            });
            if let Some(sample) = sample.as_mut().filter(|sample| sample.len() < SAMPLE_LIMIT) {
                sample.push(sample_cell(&item));
            }
        }
        Ok((args, sample))
    }
}

/// `checkSQLiteCopyColumns`: a copied SQLite table fills only integer, real, text and blob columns, none of them
/// filled by the database.
fn check_copy_columns(columns: &[Column]) -> Result<(), ImportIssue> {
    for field in columns {
        if field.Generated || field.Identity || field.Default.String.to_lowercase().contains("nextval(") {
            return Err(ImportIssue::new("target_unavailable"));
        }
        if !matches!(import_values::base_type(field).as_str(), "BIGINT" | "DOUBLE PRECISION" | "TEXT" | "BYTEA") {
            return Err(ImportIssue::new("target_unavailable"));
        }
    }
    Ok(())
}

/// `checkSQLiteCopyMapping`: every column, from the field of the same name or declared type.
fn check_copy_mapping(input: &Input, names: &[String], binding: &Binding, columns: &[Column]) -> Result<(), ImportIssue> {
    let mapping = input.mapping.as_deref().unwrap_or_default();
    let total = columns.len();
    if mapping.len() != names.len()
        || mapping.len() != total
        || binding.fields.len() != total
        || input.source_types.as_ref().is_some_and(|types| types.len() != total)
    {
        return Err(ImportIssue::new("invalid_mapping"));
    }
    for (pair, field) in mapping.iter().zip(&binding.fields) {
        let matches = match &input.source_types {
            None => pair.source == pair.target,
            Some(types) => types.get(&pair.source).is_some_and(|declared| *declared == import_values::base_type(&columns[*field])),
        };
        if !matches {
            return Err(ImportIssue::new("invalid_mapping"));
        }
    }
    Ok(())
}

/// `matchedSQLiteCopyDigest`: the digest of a preview that found the rows already in place.
fn matched_copy_digest(digest: &str) -> String {
    hex(&Sha256::digest(format!("codeyard-sqlite-copy-already-matches-v1\0{digest}").as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `sqliteCopyRows`: each row's PostgreSQL binary record (`record_send`), hashed, with its multiplicity.
#[derive(Default)]
struct CopyRows(HashMap<[u8; 32], usize>);

impl CopyRows {
    fn add(&mut self, binding: &Binding, columns: &[Column], args: &[Bound]) -> Result<(), ImportIssue> {
        let mut record = (args.len() as u32).to_be_bytes().to_vec();
        for (arg, field) in args.iter().zip(&binding.fields) {
            let arg = arg.text();
            let text = arg.unwrap_or_default();
            let invalid = ImportIssue::new("invalid_value");
            let (oid, data): (u32, Vec<u8>) = match import_values::base_type(&columns[*field]).as_str() {
                "BIGINT" => (20, if arg.is_some() { text.parse::<i64>().map_err(|_| invalid)?.to_be_bytes().to_vec() } else { Vec::new() }),
                "DOUBLE PRECISION" => {
                    (701, if arg.is_some() { text.parse::<f64>().map_err(|_| invalid)?.to_bits().to_be_bytes().to_vec() } else { Vec::new() })
                }
                "TEXT" => (25, text.as_bytes().to_vec()),
                "BYTEA" => (17, if arg.is_some() { decode_hex(text.strip_prefix("\\x").unwrap_or(text)).ok_or(invalid)? } else { Vec::new() }),
                _ => return Err(ImportIssue::new("invalid_mapping")),
            };
            record.extend_from_slice(&oid.to_be_bytes());
            match arg {
                None => record.extend_from_slice(&u32::MAX.to_be_bytes()),
                Some(_) => {
                    record.extend_from_slice(&(data.len() as u32).to_be_bytes());
                    record.extend_from_slice(&data);
                }
            }
        }
        *self.0.entry(Sha256::digest(&record).into()).or_default() += 1;
        Ok(())
    }

    /// Whether the table holds exactly these rows: `Ok(false)` when it is empty, a conflict when it holds others.
    async fn matches(&self, client: &tokio_postgres::Client, object: &Object, binding: &Binding, columns: &[Column]) -> Result<bool, ImportIssue> {
        let names: Vec<String> = binding.fields.iter().map(|field| crate::data::quote(&columns[*field].Name)).collect();
        let statement = format!(
            "SELECT pg_catalog.sha256(pg_catalog.record_send(ROW({}))) FROM ONLY {} LIMIT {}",
            names.join(","),
            crate::data::qualified(object),
            MAX_ROWS + 1
        );
        let unavailable = ImportIssue::new("target_unavailable");
        let rows = client.query(&statement, &[]).await.map_err(|_| unavailable)?;
        let mut seen: HashMap<[u8; 32], usize> = HashMap::new();
        for row in &rows {
            let sum: Vec<u8> = row.try_get(0).map_err(|_| unavailable)?;
            let key: [u8; 32] = sum.try_into().map_err(|_| unavailable)?;
            let count = seen.entry(key).or_default();
            *count += 1;
            if *count > self.0.get(&key).copied().unwrap_or_default() {
                return Err(ImportIssue::new("conflict"));
            }
        }
        if seen.is_empty() {
            return Ok(false);
        }
        if self.0.iter().any(|(key, count)| seen.get(key).copied().unwrap_or_default() != *count) {
            return Err(ImportIssue::new("conflict"));
        }
        Ok(true)
    }
}

/// Go's `hex.DecodeString`.
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    bytes.chunks(2).map(|pair| Some((char::from(pair[0]).to_digit(16)? << 4 | char::from(pair[1]).to_digit(16)?) as u8)).collect()
}

/// `nativeImportDigest`: the document and everything the review read about the table.
fn digest(source: &Source, object: &Object, input: &Input, data: &[u8], identity: &str, columns: &[Column]) -> String {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Metadata<'a> {
        Target: crate::data::LayoutSource<'a>,
        Object: &'a Object,
        Format: &'a str,
        Environment: &'a str,
        Mapping: &'a Option<Vec<Mapping>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        SourceTypes: Option<&'a BTreeMap<String, String>>,
        Identity: &'a str,
        Columns: &'a [Column],
    }
    let metadata = crate::json::go_encode(&Metadata {
        Target: crate::data::LayoutSource::of(source, false),
        Object: object,
        Format: &input.format,
        Environment: &input.environment,
        Mapping: &input.mapping,
        SourceTypes: input.source_types.as_ref().filter(|types| !types.is_empty()),
        Identity: identity,
        Columns: columns,
    })
    .unwrap_or_default();
    let mut hash = Sha256::new();
    hash.update(b"codeyard-native-import-v1\0");
    hash.update(data);
    hash.update([0]);
    hash.update(metadata.as_bytes());
    hex(&hash.finalize())
}

/// `lockNativeImportTarget` for PostgreSQL: lock the table, then read its identity and columns.
/// Fails with whether the server refused a permission (`nativeImportPermissionDenied`).
pub(crate) async fn lock_target(client: &tokio_postgres::Client, object: &Object, apply: bool) -> Result<(String, Vec<Column>), bool> {
    let visible = async || crate::browse::require_visible(client, object).await.map_err(|issue| issue == crate::issue::Issue::PermissionDenied);
    let denied = |error: tokio_postgres::Error| sqlstate(&error) == Some("42501");
    visible().await?;
    // DDL and concurrent writers cannot change the reviewed structure while inserting.
    let mode = if apply { "SHARE ROW EXCLUSIVE" } else { "ACCESS SHARE" };
    client.batch_execute(&format!("LOCK TABLE ONLY {} IN {mode} MODE", crate::data::qualified(object))).await.map_err(denied)?;
    visible().await?;
    client.batch_execute(&format!("SET LOCAL search_path TO pg_catalog, {}", crate::data::quote(&object.schema))).await.map_err(denied)?;
    let row = client.query_one(crate::sql_write::TARGET_IDENTITY, &[&object.schema, &object.name]).await.map_err(denied)?;
    let identity: String = row.try_get(0).map_err(|_| false)?;
    if identity.len() > crate::sql_write::IDENTITY_LIMIT {
        return Err(false);
    }
    let columns = crate::changes::columns(client, object).await.map_err(|_| false)?;
    Ok((identity, columns))
}

/// `protectClassifiedPostgresTarget`: whether a policy that classifies endpoints lets this table be written.
pub(crate) async fn classified_target_safe(client: &tokio_postgres::Client, object: &Object, columns: &[Column]) -> bool {
    if !columns.iter().all(import_values::type_supported) {
        return false;
    }
    let answer = client.query(crate::sql_write::UNSAFE_OPERATORS, &[&object.schema, &object.name]).await;
    matches!(answer, Ok(rows) if rows.first().and_then(|row| row.try_get::<_, bool>(0).ok()) == Some(false))
}

/// The review state a walk fills in: the binding, the preview cells, the copied rows and the values to insert.
struct Review<'a> {
    input: &'a Input,
    columns: &'a [Column],
    apply: bool,
    /// MySQL's session offset, when the target is a MySQL table.
    mysql: Option<Option<i64>>,
    binding: Option<Binding>,
    preview: Option<Grid>,
    expected: Option<CopyRows>,
    args: Vec<Args>,
}

impl Visit for Review<'_> {
    fn fields(&mut self, names: &[String]) -> Result<(), ImportIssue> {
        let mapping = self.input.mapping.as_deref().unwrap_or_default();
        let mut binding = resolve(mapping, names, self.columns, self.mysql.is_some())?;
        binding.zone = self.mysql.flatten();
        if self.expected.is_some() {
            check_copy_mapping(self.input, names, &binding, self.columns)?;
        }
        if !self.apply {
            let shown: Vec<String> = binding.fields.iter().take(SAMPLE_LIMIT).map(|field| self.columns[*field].Name.clone()).collect();
            let hidden = binding.fields.len() - shown.len();
            self.preview = Some(Grid { columns: shown, rows: Vec::new(), more_rows: false, hidden_columns: hidden });
        }
        self.binding = Some(binding);
        Ok(())
    }

    fn row(&mut self, row: usize, values: &[Raw]) -> Result<(), ImportIssue> {
        let binding = self.binding.as_ref().expect("fields come first");
        let (args, samples) = binding.bind(self.columns, &self.input.format, row, values, !self.apply && row <= SAMPLE_LIMIT)?;
        if let (Some(samples), Some(preview)) = (samples, self.preview.as_mut()) {
            preview.rows.push(samples);
        }
        if let Some(expected) = self.expected.as_mut() {
            expected.add(binding, self.columns, &args)?;
        }
        if self.apply {
            self.args.push(args);
        }
        Ok(())
    }
}

/// `checkDatabaseWritePolicy` for an apply: whether the policy classifies endpoints, or a refusal.
fn policy_classified(source: &Source, environment: &str) -> Result<bool, Stop> {
    let policy = crate::policy::current().map_err(|_| Stop::Denied)?;
    let ssh = source.ssh_bastion.as_deref().unwrap_or_default();
    if !policy.allows(&source.engine, &source.host, source.port, &source.database, ssh, environment) {
        return Err(Stop::Denied);
    }
    Ok(policy.classified())
}

pub(crate) fn sqlstate(error: &tokio_postgres::Error) -> Option<&str> {
    error.as_db_error().map(|server| server.code().code())
}

/// `nativeImportKnownConflict`.
pub(crate) fn known_conflict(error: &tokio_postgres::Error) -> bool {
    sqlstate(error).is_some_and(|code| matches!(code, "40000" | "40001" | "40002" | "40P01") || code.len() == 5 && code.starts_with("23"))
}

/// `nativeImportOnDatabase` and `applyNativeImport` for PostgreSQL.
#[allow(clippy::too_many_arguments)]
async fn on_database(
    client: &tokio_postgres::Client,
    operation: &str,
    source: &Source,
    object: &Object,
    input: &Input,
    data: &[u8],
    committing: &Flag<bool>,
) -> Result<Receipt, Stop> {
    let apply = operation == APPLY;
    client.batch_execute(if apply { "BEGIN" } else { "BEGIN READ ONLY" }).await.map_err(|_| stop("target_unavailable"))?;
    let (identity, columns) = lock_target(client, object, apply).await.map_err(|_| stop("target_unavailable"))?;
    let target_fields = target_fields(&columns, false)?;
    let copying = input.format == COPY_FORMAT;
    if copying {
        check_copy_columns(&columns)?;
    }
    if operation == INSPECT {
        let (source_fields, rows) = walk(&input.format, data, &mut Count)?;
        return Ok(Receipt { already_matches: false, rows, source_fields, target_fields, preview: None, digest: String::new() });
    }
    let mut digest = digest(source, object, input, data, &identity, &columns);
    if apply && digest != input.digest && !(copying && matched_copy_digest(&digest) == input.digest) {
        return Err(stop("review_changed"));
    }
    let mut review =
        Review { input, columns: &columns, apply, mysql: None, binding: None, preview: None, expected: copying.then(CopyRows::default), args: Vec::new() };
    let (source_fields, rows) = walk(&input.format, data, &mut review)?;
    let binding = review.binding.take().expect("a walk with rows resolved the mapping");
    let mut already_matches = false;
    if let Some(expected) = &review.expected {
        if expected.matches(client, object, &binding, &columns).await? {
            if apply {
                return Ok(Receipt::applied(rows));
            }
            already_matches = true;
            digest = matched_copy_digest(&digest);
        } else if apply && digest != input.digest {
            // A preview showing zero writes cannot authorize filling a newly emptied table.
            return Err(stop("review_changed"));
        }
    }
    if !apply {
        let mut preview = review.preview.take().expect("a preview");
        preview.more_rows = rows > preview.rows.len();
        return Ok(Receipt { already_matches, rows, source_fields, target_fields, preview: Some(preview), digest });
    }
    // applyNativeImport
    let classified = policy_classified(source, &input.environment)?;
    if classified && !classified_target_safe(client, object, &columns).await {
        return Err(Stop::Denied);
    }
    let names: Vec<String> = binding.fields.iter().map(|field| crate::data::quote(&columns[*field].Name)).collect();
    let parameters: Vec<String> =
        binding.fields.iter().enumerate().map(|(index, field)| format!("CAST(${}::text AS {})", index + 1, columns[*field].ComparisonType)).collect();
    let insert = format!("INSERT INTO {} ({}) VALUES ({})", crate::data::qualified(object), names.join(", "), parameters.join(", "));
    let insert = client.prepare(&insert).await.map_err(|error| if known_conflict(&error) { stop("conflict") } else { stop("target_unavailable") })?;
    for (index, args) in review.args.iter().enumerate() {
        let row = index + 1;
        let args: Vec<Option<&str>> = args.iter().map(Bound::text).collect();
        let values: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = args.iter().map(|arg| arg as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
        match client.execute(&insert, &values).await {
            Ok(1) => {}
            Ok(_) => return Err(Stop::Issue(ImportIssue::at("conflict", row, 0))),
            Err(error) if sqlstate(&error) == Some("42501") => return Err(stop("target_unavailable")),
            Err(_) => return Err(Stop::Issue(ImportIssue::at("conflict", row, 0))),
        }
    }
    if let Some(expected) = &review.expected
        && !expected.matches(client, object, &binding, &columns).await?
    {
        return Err(stop("conflict"));
    }
    // `enforceClassifiedDatabaseCommit`: the policy once more, which may not have started classifying endpoints.
    if policy_classified(source, &input.environment)? && !classified {
        return Err(Stop::Denied);
    }
    committing.set(true);
    match client.batch_execute("COMMIT").await {
        Ok(()) => Ok(Receipt::applied(rows)),
        Err(error) if known_conflict(&error) => Err(stop("conflict")),
        Err(_) => Err(stop("commit_unconfirmed")),
    }
}

/// `executeNativeImport` for a PostgreSQL table: the policy for an apply, the request checks, then the work. An
/// inspection or preview is read-only, so SIGTERM and the budget cancel its statement; an apply is writable, so
/// SIGTERM ends the process unless an SSH hop is in use. A SQL Server import reads only its own, stricter policy,
/// after the request checks (see [`crate::sqlserver_import`]).
pub async fn run(operation: &str, source: &Source, object: Option<&Object>, input: Option<&Input>) -> Result<Receipt, Stop> {
    let apply = operation == APPLY;
    let (Some(object), Some(input)) = (object, input) else { return Err(stop("invalid_request")) };
    let sqlserver = source.engine == "sqlserver";
    if apply && !sqlserver {
        policy_classified(source, &input.environment)?;
    }
    let data = validate(operation, source, object, input)?;
    if sqlserver {
        return crate::sqlserver_import::run(operation, source, object, input, &data).await;
    }
    if source.engine == "mysql" {
        return run_mysql(operation, source, object, input, &data).await;
    }
    if postgres::settings(source).is_err() {
        return Err(stop("target_unavailable"));
    }
    let ssh = source.ssh_bastion.as_deref().is_some_and(|ssh| !ssh.is_empty());
    let interrupts = if apply { Interrupts { sigterm: ssh, cancel: false } } else { Interrupts { sigterm: true, cancel: true } };
    let committing = Flag::new(false);
    let result = postgres::with_session_interrupts(source, BUDGET, interrupts, async |session| {
        on_database(&session.client, operation, source, object, input, &data, &committing).await
    })
    .await;
    match result {
        Err(stopped) if stopped == stop("cancelled") && committing.get() => Err(stop("commit_unconfirmed")),
        other => other,
    }
}

impl From<crate::mysql::Error> for Stop {
    fn from(error: crate::mysql::Error) -> Self {
        if error == crate::mysql::Error::Timeout { stop("cancelled") } else { stop("target_unavailable") }
    }
}

impl crate::mysql::ConnFailure for Stop {}

/// `nativeImportKnownConflict` for a MySQL error.
fn mysql_conflict(error: &crate::mysql::Error) -> bool {
    matches!(error, crate::mysql::Error::Server { state, .. }
        if matches!(state.as_str(), "40000" | "40001" | "40002" | "40P01") || state.len() == 5 && state.starts_with("23"))
}

/// `executeNativeImport` for a MySQL table. Go listens for SIGTERM only with an SSH hop.
async fn run_mysql(operation: &str, source: &Source, object: &Object, input: &Input, data: &[u8]) -> Result<Receipt, Stop> {
    if crate::mysql::settings(source).is_err() {
        return Err(stop("target_unavailable"));
    }
    let committing = Flag::new(false);
    let deadline = std::time::Instant::now() + BUDGET;
    let result = crate::mysql::run_conn(source, BUDGET, deadline, false, async |conn: &mut crate::mysql::Conn| {
        let result = on_mysql(conn, operation, source, object, input, data, &committing, deadline).await;
        if result.is_err() && !committing.get() {
            let _ = conn.exec("ROLLBACK").await;
        }
        result
    })
    .await;
    match result {
        Err(stopped) if stopped == stop("cancelled") && committing.get() => Err(stop("commit_unconfirmed")),
        other => other,
    }
}

/// `nativeImportOnDatabase` and `applyNativeImport` for MySQL.
#[allow(clippy::too_many_arguments)]
async fn on_mysql(
    conn: &mut crate::mysql::Conn,
    operation: &str,
    source: &Source,
    object: &Object,
    input: &Input,
    data: &[u8],
    committing: &Flag<bool>,
    deadline: std::time::Instant,
) -> Result<Receipt, Stop> {
    use crate::mysql::Error;
    let apply = operation == APPLY;
    // `nativeImportTargetError`: the budget, or a target that cannot be read.
    let target_error = || if std::time::Instant::now() >= deadline { stop("cancelled") } else { stop("target_unavailable") };
    conn.exec(if apply { "START TRANSACTION" } else { "START TRANSACTION READ ONLY" }).await.map_err(|_| target_error())?;
    let (identity, columns, zone) = crate::mysql_sql_write::lock_target(conn, object, apply).await.map_err(|_| target_error())?;
    let target_fields = target_fields(&columns, true)?;
    if operation == INSPECT {
        let (source_fields, rows) = walk(&input.format, data, &mut Count)?;
        return Ok(Receipt { already_matches: false, rows, source_fields, target_fields, preview: None, digest: String::new() });
    }
    let digest = digest(source, object, input, data, &identity, &columns);
    if apply && digest != input.digest {
        return Err(stop("review_changed"));
    }
    let mut review = Review { input, columns: &columns, apply, mysql: Some(zone), binding: None, preview: None, expected: None, args: Vec::new() };
    let (source_fields, rows) = walk(&input.format, data, &mut review)?;
    let binding = review.binding.take().expect("a walk with rows resolved the mapping");
    if !apply {
        let mut preview = review.preview.take().expect("a preview");
        preview.more_rows = rows > preview.rows.len();
        return Ok(Receipt { already_matches: false, rows, source_fields, target_fields, preview: Some(preview), digest });
    }
    // applyNativeImport: checked keys and strict values, whatever the session had.
    let failed = |error: Error| if error == Error::Timeout { stop("cancelled") } else { stop("failed") };
    conn.exec("SET SESSION foreign_key_checks=1, unique_checks=1").await.map_err(failed)?;
    conn.exec("SET SESSION sql_mode = CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'STRICT_ALL_TABLES'), sql_notes = 1").await.map_err(failed)?;
    // A policy that classifies endpoints needs nothing more here: MySQL imports are scoped to the reviewed table.
    policy_classified(source, &input.environment)?;
    let names: Vec<String> = binding.fields.iter().map(|field| crate::mysql::quote(&columns[*field].Name)).collect();
    let insert = format!("INSERT INTO {} ({}) VALUES ({})", crate::mysql_catalog::qualified(object), names.join(", "), vec!["?"; names.len()].join(", "));
    let mut prepared = conn.prepare(&insert).await.map_err(|error| if mysql_conflict(&error) { stop("conflict") } else { target_error() })?;
    let mut outcome = Ok(());
    for (index, args) in review.args.iter().enumerate() {
        let row = index + 1;
        let arguments: Vec<crate::parameters::Typed> = args.iter().map(Bound::typed).collect();
        let written = match conn.execute(&mut prepared, &arguments).await {
            Ok(rows) => rows.close().await,
            Err(error) => Err(error),
        };
        outcome = match written {
            Err(Error::Timeout) => Err(stop("cancelled")),
            Err(Error::Server { number: 1044 | 1045 | 1142 | 1143 | 1227 | 1370, .. }) => Err(stop("target_unavailable")),
            Err(_) => Err(Stop::Issue(ImportIssue::at("conflict", row, 0))),
            Ok(()) if conn.affected_rows() != 1 => Err(Stop::Issue(ImportIssue::at("conflict", row, 0))),
            Ok(()) => match crate::mysql_catalog::row(conn, "SHOW COUNT(*) WARNINGS", &[]).await {
                Ok(count) if count.first().cloned().flatten().as_deref() == Some("0") => Ok(()),
                Ok(count) if count.first().cloned().flatten().is_some_and(|count| count.parse::<u64>().is_ok()) => {
                    Err(Stop::Issue(ImportIssue::at("invalid_value", row, 0)))
                }
                Err(error) if error.interrupted() => Err(stop("cancelled")),
                _ => Err(stop("failed")),
            },
        };
        if outcome.is_err() {
            break;
        }
    }
    let closed = conn.close_statement(prepared).await;
    outcome?;
    closed.map_err(failed)?;
    // `enforceClassifiedDatabaseCommit`: the policy once more.
    policy_classified(source, &input.environment)?;
    committing.set(true);
    match conn.exec("COMMIT").await {
        Ok(()) => Ok(Receipt::applied(rows)),
        Err(error) if mysql_conflict(&error) => {
            committing.set(false);
            Err(stop("conflict"))
        }
        Err(_) => Err(stop("commit_unconfirmed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(text: &str) -> Result<Vec<Vec<String>>, ()> {
        let mut reader = CsvReader { data: text.as_bytes(), position: 0 };
        let mut out = Vec::new();
        while let Some(record) = reader.read_record()? {
            out.push(record.into_iter().map(|field| String::from_utf8(field).unwrap()).collect());
        }
        Ok(out)
    }

    #[test]
    fn csv_reads_as_go_does() {
        assert_eq!(records("a,b\r\n1,\"x\"\"y\"\n\n\"m\nn\",2\r").unwrap(), vec![vec!["a", "b"], vec!["1", "x\"y"], vec!["m\nn", "2"]]);
        assert_eq!(records("\"a\r\nb\",c\n").unwrap(), vec![vec!["a\nb", "c"]]);
        assert_eq!(records("a\rb,c").unwrap(), vec![vec!["a\rb", "c"]]);
        assert_eq!(records(",\n").unwrap(), vec![vec!["", ""]]);
        assert!(records("a\"b").is_err());
        assert!(records("\"a\"b").is_err());
        assert!(records("\"a").is_err());
        assert!(records("\"a\" ,b").is_err());
        assert_eq!(records("\r\n\r\na").unwrap(), vec![vec!["a"]]);
        assert_eq!(records("\"\"\n").unwrap(), vec![vec![""]]);
        assert_eq!(records("a,\"b\n\nc\"\n").unwrap(), vec![vec!["a", "b\n\nc"]]);
    }

    #[test]
    fn unquote_follows_go() {
        let text = |input: &str| unquote(input.as_bytes()).map(|out| String::from_utf8(out).unwrap());
        assert_eq!(text("\"a\\tb\\u00e9\\x41\\101\\\"\""), Some("a\tbéAA\"".into()));
        assert_eq!(text("`a\r\\b`"), Some("a\\b".into()));
        assert_eq!(text("'x'"), Some("x".into()));
        assert_eq!(text("''"), Some(String::new()));
        assert_eq!(text("'ab'"), None);
        assert_eq!(text("\"a\"b\""), None);
        assert_eq!(text("\"\\'\""), None);
        assert_eq!(text("\"\\400\""), None);
        assert_eq!(text("\"\\ud800\""), None);
        assert_eq!(text("\"a\nb\""), None);
        assert_eq!(unquote(b"\"\\xff\""), Some(vec![0xff]));
        assert_eq!(text("'\\''"), Some("'".into()));
        assert_eq!(text("\"\\U0001F600\""), Some("😀".into()));
        assert_eq!(text("`a`b`"), None);
        assert_eq!(text("\"\""), Some(String::new()));
        assert_eq!(text("'é'"), Some("é".into()));
    }

    #[test]
    fn jsonl_records_follow_go() {
        let record = |line: &str| parse_record(line.as_bytes());
        let parsed = record(r#" {"a": 1.50, "b": "x\u00e9", "c": {"$binary": "AQI="}, "d": null, "e": true} "#).unwrap();
        assert_eq!(parsed[0], ("a".into(), Raw::Number("1.50".into())));
        assert_eq!(parsed[2], ("c".into(), Raw::Bytes(vec![1, 2])));
        for bad in [r#"{}"#, r#"{"a":1,}"#, r#"{"a":1,"a":2}"#, r#"{"a":[1]}"#, r#"{"a":{"b":"AQI="}}"#, r#"{"a":01}"#, r#"{"a":1} x"#, r#"{"a":"\ud800"}"#] {
            assert!(record(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn utc_spelling_is_canonical() {
        assert!(canonical_utc("2024-01-02T03:04:05Z") && canonical_utc("2024-01-02T03:04:05.123456789Z"));
        assert!(!canonical_utc("2024-01-02T03:04:05.10Z") && !canonical_utc("2024-01-02T3:04:05Z") && !canonical_utc("2024-01-02T03:04:05.1234567891Z"));
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let source: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "db.example.com", "port": 5433, "database": "app", "user": "reviewer",
            "password": "secret", "read_only": true,
            "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        }))
        .unwrap();
        let object: Object = serde_json::from_value(serde_json::json!({"schema": "şema", "name": "tablö", "kind": "table"})).unwrap();
        let input: Input = serde_json::from_value(serde_json::json!({
            "format": "csv", "contents": "aWQsbmFtZQo=", "environment": "production",
            "source_types": {"name": "text"}, "mapping": [{"source": "name", "target": "isim"}],
        }))
        .unwrap();
        let columns = [Column {
            Name: "isim".into(),
            Type: "text".into(),
            Nullable: "YES".into(),
            Default: crate::changes::NullString { String: String::new(), Valid: false },
            Primary: 0,
            Generated: false,
            Identity: false,
            ComparisonType: "text".into(),
        }];
        assert_eq!(
            digest(&source, &object, &input, "name\nZoë\n".as_bytes(), "identity-1", &columns),
            "7ad9725c063404bec59e212c7a9112c166ea2164bdade1ef0f8cf5cc6f358729"
        );
    }
}
